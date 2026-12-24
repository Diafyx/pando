//! The page map: which page content each branch sees, for every page number.
//!
//! [`PageStore`] is the interface. [`RadixMap`] is the real implementation,
//! an in-memory persistent radix tree (DESIGN.md section 3). Each branch and
//! each snapshot is a root pointer into the tree:
//!
//! - A node has 256 children. The lowest level points to pages, the levels
//!   above point to nodes. The tree is only as tall as the highest page
//!   number needs: 1 level for up to 256 pages, 2 for 65,536, 3 for about
//!   16.7 million, 4 for every `u32` page number. So a read visits at most
//!   4 nodes, however many forks came before.
//! - Fork and snapshot copy a root. Reset swaps a root. All three are O(1)
//!   and allocate nothing.
//! - A write copies only the nodes on the path from the root to the page,
//!   and only the ones another root still shares. A node or page that only
//!   one root owns is edited in place, so repeated writes to the same page
//!   cost no new memory.
//! - Diff walks two trees side by side and skips any subtree both share.
//!
//! Nodes and pages are shared with [`Arc`] reference counts. Dropping the
//! last root that reaches a node or page frees it at once. `Arc` was chosen
//! over an arena with manual counts because it is safe Rust with no unsafe
//! code, frees memory without a collector pass, and keeps [`RadixMap`]
//! `Send + Sync`, so the VFS can put it behind a `Mutex` and share it between
//! threads. An arena would make slot ids explicit, which the disk format
//! will need later, but that belongs to the durable phase.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::mem;
use std::sync::Arc;

/// SQLite page number. Pages start at 1.
pub type PageNo = u32;

/// The only page size in the spike.
pub const PAGE_SIZE: usize = 4096;

/// The content of one page.
pub type Page = [u8; PAGE_SIZE];

/// Names a branch in one [`PageStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BranchId(pub u64);

/// Names a snapshot in one [`PageStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SnapshotId(pub u64);

/// Why a [`PageStore`] call failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// No branch has this id, or it was dropped.
    UnknownBranch(BranchId),
    /// No snapshot has this id, or it was dropped.
    UnknownSnapshot(SnapshotId),
    /// Page 0 does not exist: pages start at 1.
    PageZero,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownBranch(id) => write!(f, "unknown branch {}", id.0),
            Self::UnknownSnapshot(id) => write!(f, "unknown snapshot {}", id.0),
            Self::PageZero => f.write_str("page 0 does not exist, pages start at 1"),
        }
    }
}

impl std::error::Error for Error {}

/// Anything that stores branches of pages. The radix map and the test model
/// both implement it, so tests and the VFS can swap one for the other.
pub trait PageStore {
    /// A new empty branch.
    fn create_branch(&mut self) -> BranchId;

    /// A new branch that starts with the same pages as `from`. O(1) in the
    /// radix map.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `from` does not exist.
    fn fork(&mut self, from: BranchId) -> Result<BranchId, Error>;

    /// The page, or `None` if it was never written (it then reads as zeros).
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `branch` does not exist, and
    /// [`Error::PageZero`] if `page` is 0.
    fn get(&self, branch: BranchId, page: PageNo) -> Result<Option<&Page>, Error>;

    /// Stores `data` as the page in this branch only.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `branch` does not exist, and
    /// [`Error::PageZero`] if `page` is 0.
    fn put(&mut self, branch: BranchId, page: PageNo, data: &Page) -> Result<(), Error>;

    /// The database size in pages: the highest page kept, or 0 if there is
    /// none. Pages start at 1, so this is the page count SQLite expects.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `branch` does not exist.
    fn len(&self, branch: BranchId) -> Result<PageNo, Error>;

    /// Forget every page above `pages`.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `branch` does not exist.
    fn truncate(&mut self, branch: BranchId, pages: PageNo) -> Result<(), Error>;

    /// Save the branch's current state. O(1) in the radix map.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `branch` does not exist.
    fn snapshot(&mut self, branch: BranchId) -> Result<SnapshotId, Error>;

    /// Make the branch equal to the snapshot again. O(1) in the radix map.
    /// The snapshot may come from any branch, and it stays valid.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] or [`Error::UnknownSnapshot`] if either does
    /// not exist.
    fn reset(&mut self, branch: BranchId, to: SnapshotId) -> Result<(), Error>;

    /// Removes the branch. Pages no other branch or snapshot uses are freed.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if `branch` does not exist.
    fn drop_branch(&mut self, branch: BranchId) -> Result<(), Error>;

    /// Removes the snapshot. Pages no branch or other snapshot uses are
    /// freed.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownSnapshot`] if `snapshot` does not exist.
    fn drop_snapshot(&mut self, snapshot: SnapshotId) -> Result<(), Error>;

    /// Page numbers whose content differs between the two branches, sorted.
    /// A page differs when [`PageStore::get`] returns something different
    /// for it: a page kept in only one branch differs, even if it is all
    /// zeros.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] if either branch does not exist.
    fn diff(&self, a: BranchId, b: BranchId) -> Result<Vec<PageNo>, Error>;
}

/// Children per node.
const FANOUT: usize = 256;

/// One node of the tree. A node at level 1 holds pages, a node at level 2 or
/// more holds nodes of the level below.
#[derive(Clone)]
enum Node {
    Inner([Option<Arc<Node>>; FANOUT]),
    Leaf([Option<Arc<Page>>; FANOUT]),
}

impl Node {
    fn empty(level: usize) -> Self {
        if level == 1 {
            Self::Leaf(std::array::from_fn(|_| None))
        } else {
            Self::Inner(std::array::from_fn(|_| None))
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Inner(children) => children.iter().all(Option::is_none),
            Self::Leaf(pages) => pages.iter().all(Option::is_none),
        }
    }
}

/// What a branch or snapshot points at. The tree under `node` has `height`
/// levels. An empty tree has no node and height 0.
#[derive(Clone, Default)]
struct Root {
    height: usize,
    node: Option<Arc<Node>>,
}

/// The tree key of a page: its number minus 1, so pages 1 to 256 fit in one
/// leaf.
fn key_of(page: PageNo) -> Result<u32, Error> {
    page.checked_sub(1).ok_or(Error::PageZero)
}

/// The child index of `key` in a node at `level` (1 is the lowest).
fn index(key: u32, level: usize) -> usize {
    usize::from(key.to_le_bytes()[level - 1])
}

/// The lowest key of child `i` of a node at `level`, inside a subtree whose
/// lowest key is `base`.
fn child_base(base: u32, i: usize, level: usize) -> u32 {
    let i = u32::try_from(i).expect("a child index is below 256");
    base | (i << (8 * (level - 1)))
}

/// The number of levels a tree needs to hold `key`.
fn height_for(key: u32) -> usize {
    let bits = u32::BITS - key.leading_zeros();
    usize::try_from(bits.div_ceil(8).max(1)).expect("at most 4 levels")
}

/// Whether a tree of `height` levels can hold `key`.
fn fits(key: u32, height: usize) -> bool {
    height >= 4 || (height > 0 && u64::from(key) < 1u64 << (8 * height))
}

/// Counts of nodes and pages created, for tests and benchmarks.
#[derive(Clone, Copy, Default)]
struct Allocs {
    nodes: u64,
    pages: u64,
}

/// Returns the node behind `arc` for writing, first copying it if another
/// root shares it.
fn make_unique<'a>(arc: &'a mut Arc<Node>, allocs: &mut Allocs) -> &'a mut Node {
    if Arc::get_mut(arc).is_none() {
        allocs.nodes += 1;
    }
    Arc::make_mut(arc)
}

fn put_at(slot: &mut Option<Arc<Node>>, level: usize, key: u32, data: &Page, allocs: &mut Allocs) {
    let arc = slot.get_or_insert_with(|| {
        allocs.nodes += 1;
        Arc::new(Node::empty(level))
    });
    match make_unique(arc, allocs) {
        Node::Inner(children) => put_at(
            &mut children[index(key, level)],
            level - 1,
            key,
            data,
            allocs,
        ),
        Node::Leaf(pages) => {
            let entry = &mut pages[index(key, 1)];
            if let Some(page) = entry
                && let Some(page) = Arc::get_mut(page)
            {
                page.copy_from_slice(data);
            } else {
                allocs.pages += 1;
                *entry = Some(Arc::new(*data));
            }
        }
    }
}

/// Removes every key at or above `limit` from the subtree in `slot`. Only
/// nodes on the path to `limit` are copied.
fn trim(slot: &mut Option<Arc<Node>>, level: usize, limit: u32, allocs: &mut Allocs) {
    let Some(arc) = slot else { return };
    let i = index(limit, level);
    let node = make_unique(arc, allocs);
    match node {
        Node::Inner(children) => {
            children[i + 1..].fill(None);
            trim(&mut children[i], level - 1, limit, allocs);
        }
        Node::Leaf(pages) => pages[i..].fill(None),
    }
    if node.is_empty() {
        *slot = None;
    }
}

/// Where [`diff_at`] puts its result.
#[derive(Default)]
struct DiffOut {
    pages: Vec<PageNo>,
    /// Nodes opened, to show that shared subtrees are skipped.
    opened: usize,
}

/// Adds to `out` the page numbers that differ between two subtrees at the
/// same `level` whose lowest key is `base`.
fn diff_at(
    a: Option<&Arc<Node>>,
    b: Option<&Arc<Node>>,
    level: usize,
    base: u32,
    out: &mut DiffOut,
) {
    match (a, b) {
        (None, None) => return,
        (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return,
        _ => {}
    }
    out.opened += 1;
    let a = a.map(AsRef::as_ref);
    let b = b.map(AsRef::as_ref);
    if level == 1 {
        fn pages(node: Option<&Node>, i: usize) -> Option<&Arc<Page>> {
            match node {
                Some(Node::Leaf(pages)) => pages[i].as_ref(),
                _ => None,
            }
        }
        for i in 0..FANOUT {
            let same = match (pages(a, i), pages(b, i)) {
                (None, None) => true,
                (Some(x), Some(y)) => Arc::ptr_eq(x, y) || x == y,
                _ => false,
            };
            if !same {
                out.pages.push(child_base(base, i, 1) + 1);
            }
        }
    } else {
        fn child(node: Option<&Node>, i: usize) -> Option<&Arc<Node>> {
            match node {
                Some(Node::Inner(children)) => children[i].as_ref(),
                _ => None,
            }
        }
        for i in 0..FANOUT {
            diff_at(
                child(a, i),
                child(b, i),
                level - 1,
                child_base(base, i, level),
                out,
            );
        }
    }
}

/// Counts the nodes and pages under `node` not yet in the sets.
fn count(node: &Arc<Node>, nodes: &mut HashSet<*const Node>, pages: &mut HashSet<*const Page>) {
    if !nodes.insert(Arc::as_ptr(node)) {
        // Already counted, with everything below it.
        return;
    }
    match node.as_ref() {
        Node::Inner(children) => {
            for child in children.iter().flatten() {
                count(child, nodes, pages);
            }
        }
        Node::Leaf(leaf) => {
            for page in leaf.iter().flatten() {
                pages.insert(Arc::as_ptr(page));
            }
        }
    }
}

/// Memory and work counters of a [`RadixMap`], from [`RadixMap::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Live branches.
    pub branches: usize,
    /// Live snapshots.
    pub snapshots: usize,
    /// Distinct nodes reachable from any branch or snapshot. A node shared
    /// by many roots counts once.
    pub live_nodes: usize,
    /// Distinct pages reachable from any branch or snapshot.
    pub live_pages: usize,
    /// Estimated heap bytes: nodes, pages, their reference counts and the
    /// branch and snapshot tables. Allocator overhead is not included.
    pub approx_bytes: usize,
    /// Nodes created since the map was made, new or copied. Never goes down.
    pub nodes_allocated: u64,
    /// Pages created since the map was made. Never goes down.
    pub pages_allocated: u64,
}

/// The in-memory persistent radix page map. See the [module docs](self).
///
/// It is `Send + Sync`, so it can be shared between threads behind a
/// `Mutex` or `RwLock`.
#[derive(Default)]
pub struct RadixMap {
    branches: HashMap<BranchId, Root>,
    snapshots: HashMap<SnapshotId, Root>,
    next_branch: u64,
    next_snapshot: u64,
    allocs: Allocs,
}

impl RadixMap {
    /// An empty map with no branches.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn root(&self, branch: BranchId) -> Result<&Root, Error> {
        self.branches
            .get(&branch)
            .ok_or(Error::UnknownBranch(branch))
    }

    fn add_branch(&mut self, root: Root) -> BranchId {
        let id = BranchId(self.next_branch);
        self.next_branch += 1;
        self.branches.insert(id, root);
        id
    }

    /// Walks to `page` and returns it with the number of nodes visited.
    fn lookup(&self, branch: BranchId, page: PageNo) -> Result<(Option<&Page>, usize), Error> {
        let root = self.root(branch)?;
        let key = key_of(page)?;
        if !fits(key, root.height) {
            return Ok((None, 0));
        }
        let mut level = root.height;
        let mut next = root.node.as_ref();
        let mut visited = 0;
        while let Some(node) = next {
            visited += 1;
            match node.as_ref() {
                Node::Inner(children) => {
                    next = children[index(key, level)].as_ref();
                    level -= 1;
                }
                Node::Leaf(pages) => return Ok((pages[index(key, 1)].as_deref(), visited)),
            }
        }
        Ok((None, visited))
    }

    /// The number of tree nodes a read of `page` visits. It depends only on
    /// the branch's highest page, never on how many forks came before. Used
    /// by tests and benchmarks.
    ///
    /// # Errors
    ///
    /// Same as [`PageStore::get`].
    pub fn nodes_visited(&self, branch: BranchId, page: PageNo) -> Result<usize, Error> {
        self.lookup(branch, page).map(|(_, visited)| visited)
    }

    /// Counts live nodes, pages and memory. It walks every distinct node
    /// once, so it costs time in proportion to the live nodes: call it to
    /// measure, not on a hot path.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let mut nodes = HashSet::new();
        let mut pages = HashSet::new();
        for root in self.branches.values().chain(self.snapshots.values()) {
            if let Some(node) = &root.node {
                count(node, &mut nodes, &mut pages);
            }
        }
        // Each Arc allocation holds two counters next to the value.
        let counters = 2 * mem::size_of::<usize>();
        let entry = mem::size_of::<u64>() + mem::size_of::<Root>();
        let approx_bytes = nodes.len() * (mem::size_of::<Node>() + counters)
            + pages.len() * (PAGE_SIZE + counters)
            + (self.branches.capacity() + self.snapshots.capacity()) * entry;
        Stats {
            branches: self.branches.len(),
            snapshots: self.snapshots.len(),
            live_nodes: nodes.len(),
            live_pages: pages.len(),
            approx_bytes,
            nodes_allocated: self.allocs.nodes,
            pages_allocated: self.allocs.pages,
        }
    }
}

impl PageStore for RadixMap {
    fn create_branch(&mut self) -> BranchId {
        self.add_branch(Root::default())
    }

    fn fork(&mut self, from: BranchId) -> Result<BranchId, Error> {
        let root = self.root(from)?.clone();
        Ok(self.add_branch(root))
    }

    fn get(&self, branch: BranchId, page: PageNo) -> Result<Option<&Page>, Error> {
        self.lookup(branch, page).map(|(page, _)| page)
    }

    fn put(&mut self, branch: BranchId, page: PageNo, data: &Page) -> Result<(), Error> {
        let root = self
            .branches
            .get_mut(&branch)
            .ok_or(Error::UnknownBranch(branch))?;
        let key = key_of(page)?;
        let height = height_for(key);
        if root.node.is_none() {
            root.height = root.height.max(height);
        }
        // Grow the tree upward: the old root becomes child 0 of a new one.
        while root.height < height {
            let mut children = std::array::from_fn(|_| None);
            children[0] = root.node.take();
            root.node = Some(Arc::new(Node::Inner(children)));
            root.height += 1;
            self.allocs.nodes += 1;
        }
        put_at(&mut root.node, root.height, key, data, &mut self.allocs);
        Ok(())
    }

    fn len(&self, branch: BranchId) -> Result<PageNo, Error> {
        let root = self.root(branch)?;
        let Some(mut node) = root.node.as_ref() else {
            return Ok(0);
        };
        // Follow the last child at every level. Empty nodes are always
        // removed, so this ends at the highest page.
        let mut key = 0;
        let mut level = root.height;
        loop {
            match node.as_ref() {
                Node::Inner(children) => {
                    let (i, child) = children
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(i, c)| c.as_ref().map(|c| (i, c)))
                        .expect("a node in the tree is never empty");
                    key = child_base(key, i, level);
                    node = child;
                    level -= 1;
                }
                Node::Leaf(pages) => {
                    let i = pages
                        .iter()
                        .rposition(Option::is_some)
                        .expect("a node in the tree is never empty");
                    return Ok(child_base(key, i, 1) + 1);
                }
            }
        }
    }

    fn truncate(&mut self, branch: BranchId, pages: PageNo) -> Result<(), Error> {
        let root = self
            .branches
            .get_mut(&branch)
            .ok_or(Error::UnknownBranch(branch))?;
        // Keys run from 0, so keeping `pages` pages keeps keys below `pages`.
        if pages == 0 {
            *root = Root::default();
            return Ok(());
        }
        // Lower the tree to the height the kept pages need, keeping child 0.
        let height = height_for(pages - 1);
        for _ in height..root.height {
            root.node = match root.node.as_deref() {
                Some(Node::Inner(children)) => children[0].clone(),
                _ => None,
            };
        }
        root.height = root.height.min(height);
        if fits(pages, root.height) {
            trim(&mut root.node, root.height, pages, &mut self.allocs);
        }
        if root.node.is_none() {
            root.height = 0;
        }
        Ok(())
    }

    fn snapshot(&mut self, branch: BranchId) -> Result<SnapshotId, Error> {
        let root = self.root(branch)?.clone();
        let id = SnapshotId(self.next_snapshot);
        self.next_snapshot += 1;
        self.snapshots.insert(id, root);
        Ok(id)
    }

    fn reset(&mut self, branch: BranchId, to: SnapshotId) -> Result<(), Error> {
        // The branch is checked first, like every other method that takes one.
        let root = self
            .branches
            .get_mut(&branch)
            .ok_or(Error::UnknownBranch(branch))?;
        let saved = self.snapshots.get(&to).ok_or(Error::UnknownSnapshot(to))?;
        *root = saved.clone();
        Ok(())
    }

    fn drop_branch(&mut self, branch: BranchId) -> Result<(), Error> {
        self.branches
            .remove(&branch)
            .map(drop)
            .ok_or(Error::UnknownBranch(branch))
    }

    fn drop_snapshot(&mut self, snapshot: SnapshotId) -> Result<(), Error> {
        self.snapshots
            .remove(&snapshot)
            .map(drop)
            .ok_or(Error::UnknownSnapshot(snapshot))
    }

    fn diff(&self, a: BranchId, b: BranchId) -> Result<Vec<PageNo>, Error> {
        Ok(self.diff_out(a, b)?.pages)
    }
}

impl RadixMap {
    fn diff_out(&self, a: BranchId, b: BranchId) -> Result<DiffOut, Error> {
        let a = self.root(a)?;
        let b = self.root(b)?;
        // Line up the two trees: the shorter one is child 0 of the taller
        // one's extra levels, and every other child there is compared with
        // nothing. Those children hold only keys above every key of the
        // shorter tree, so they go in `extra`, after the rest.
        let (mut tall, short, flip) = if a.height >= b.height {
            (a.clone(), b, false)
        } else {
            (b.clone(), a, true)
        };
        let mut extra = DiffOut::default();
        let lowest = short.height.max(1);
        for level in (lowest + 1..=tall.height).rev() {
            if let Some(Node::Inner(children)) = tall.node.as_deref() {
                for (i, child) in children.iter().enumerate().skip(1) {
                    let base = child_base(0, i, level);
                    diff_at(child.as_ref(), None, level - 1, base, &mut extra);
                }
                tall.node = children[0].clone();
            } else {
                tall.node = None;
            }
        }
        tall.height = tall.height.min(lowest);
        // Two empty trees have height 0, and diff_at returns at once for
        // them, so no height check is needed here.
        let mut out = DiffOut::default();
        let (x, y) = if flip {
            (short.node.as_ref(), tall.node.as_ref())
        } else {
            (tall.node.as_ref(), short.node.as_ref())
        };
        diff_at(x, y, tall.height, 0, &mut out);
        extra.pages.sort_unstable();
        out.pages.append(&mut extra.pages);
        out.opened += extra.opened;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Weak;

    use super::*;

    #[test]
    fn diff_opens_only_the_changed_path() {
        let mut map = RadixMap::new();
        let a = map.create_branch();
        for no in (1..=u32::MAX).step_by(1 << 20) {
            map.put(a, no, &[1; PAGE_SIZE]).unwrap();
        }
        let b = map.fork(a).unwrap();
        map.put(b, 3, &[2; PAGE_SIZE]).unwrap();
        let out = map.diff_out(a, b).unwrap();
        assert_eq!(out.pages, vec![3]);
        // One node per level on each side is compared, nothing else,
        // though the tree holds 4,096 pages.
        assert_eq!(out.opened, 4);
    }

    #[test]
    fn last_owner_drop_frees_the_page() {
        let mut map = RadixMap::new();
        let a = map.create_branch();
        map.put(a, 1, &[1; PAGE_SIZE]).unwrap();
        let b = map.fork(a).unwrap();
        let s = map.snapshot(a).unwrap();
        // One page needs one leaf, which is the root and owns the page.
        let leaf: Weak<Node> = Arc::downgrade(map.branches[&a].node.as_ref().unwrap());
        map.drop_branch(a).unwrap();
        map.drop_snapshot(s).unwrap();
        assert!(leaf.upgrade().is_some(), "branch b still uses it");
        map.drop_branch(b).unwrap();
        assert!(leaf.upgrade().is_none());
        assert_eq!(map.stats().live_pages, 0);
    }

    #[test]
    fn heights() {
        assert_eq!(height_for(0), 1);
        assert_eq!(height_for(255), 1);
        assert_eq!(height_for(256), 2);
        assert_eq!(height_for(65_535), 2);
        assert_eq!(height_for(65_536), 3);
        assert_eq!(height_for(u32::MAX), 4);
        assert!(fits(255, 1));
        assert!(!fits(256, 1));
        assert!(fits(u32::MAX, 4));
        assert!(!fits(0, 0));
    }

    #[test]
    fn allocation_counters_count_every_new_node() {
        let mut map = RadixMap::new();
        let a = map.create_branch();
        // The first page needs one leaf.
        map.put(a, 1, &[1; PAGE_SIZE]).unwrap();
        assert_eq!(map.stats().nodes_allocated, 1);
        // Page 300 needs a second level: a new root above the old leaf,
        // and a second leaf.
        map.put(a, 300, &[1; PAGE_SIZE]).unwrap();
        let stats = map.stats();
        assert_eq!(stats.nodes_allocated, 3);
        assert_eq!(stats.pages_allocated, 2);
    }

    #[test]
    fn approx_bytes_adds_up_nodes_pages_and_tables() {
        let mut map = RadixMap::new();
        let a = map.create_branch();
        map.put(a, 1, &[1; PAGE_SIZE]).unwrap();
        map.put(a, 300, &[1; PAGE_SIZE]).unwrap();
        map.snapshot(a).unwrap();
        let stats = map.stats();
        assert_eq!((stats.live_nodes, stats.live_pages), (3, 2));
        // The estimate that `stats` makes, written out by hand
        // so that a change to it is deliberate.
        let counters = 2 * mem::size_of::<usize>();
        let entry = mem::size_of::<u64>() + mem::size_of::<Root>();
        let tables = map.branches.capacity() + map.snapshots.capacity();
        assert!(tables > 0);
        assert_eq!(
            stats.approx_bytes,
            3 * (mem::size_of::<Node>() + counters) + 2 * (PAGE_SIZE + counters) + tables * entry
        );
    }
}
