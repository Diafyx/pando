//! The reference model of the page store: every branch and every snapshot
//! is a full copy of its pages. Slow, but small enough to check by reading.
//!
//! It lives with the tests, not in the crate, so it is never published and
//! never mistaken for a store to use.

use std::collections::BTreeMap;

use pando::pagemap::{BranchId, Error, PAGE_SIZE, Page, PageNo, PageStore, SnapshotId};

/// The pages of one branch or snapshot.
type Pages = BTreeMap<PageNo, Page>;

/// The reference page store.
#[derive(Clone, Default)]
pub struct ModelStore {
    branches: BTreeMap<BranchId, Pages>,
    snapshots: BTreeMap<SnapshotId, Pages>,
    /// The next id to hand out. Ids are never reused.
    next: u64,
}

impl ModelStore {
    fn new_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn branch(&self, branch: BranchId) -> Result<&Pages, Error> {
        self.branches
            .get(&branch)
            .ok_or(Error::UnknownBranch(branch))
    }

    fn branch_mut(&mut self, branch: BranchId) -> Result<&mut Pages, Error> {
        self.branches
            .get_mut(&branch)
            .ok_or(Error::UnknownBranch(branch))
    }
}

impl PageStore for ModelStore {
    fn create_branch(&mut self) -> BranchId {
        let id = BranchId(self.new_id());
        self.branches.insert(id, Pages::new());
        id
    }

    fn fork(&mut self, from: BranchId) -> Result<BranchId, Error> {
        let pages = self.branch(from)?.clone();
        let id = BranchId(self.new_id());
        self.branches.insert(id, pages);
        Ok(id)
    }

    fn get(&self, branch: BranchId, page: PageNo) -> Result<Option<&Page>, Error> {
        let pages = self.branch(branch)?;
        if page == 0 {
            return Err(Error::PageZero);
        }
        Ok(pages.get(&page))
    }

    fn put(&mut self, branch: BranchId, page: PageNo, data: &Page) -> Result<(), Error> {
        let pages = self.branch_mut(branch)?;
        if page == 0 {
            return Err(Error::PageZero);
        }
        pages.insert(page, *data);
        Ok(())
    }

    fn len(&self, branch: BranchId) -> Result<PageNo, Error> {
        Ok(self
            .branch(branch)?
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0))
    }

    fn truncate(&mut self, branch: BranchId, pages: PageNo) -> Result<(), Error> {
        self.branch_mut(branch)?.retain(|&page, _| page <= pages);
        Ok(())
    }

    fn snapshot(&mut self, branch: BranchId) -> Result<SnapshotId, Error> {
        let pages = self.branch(branch)?.clone();
        let id = SnapshotId(self.new_id());
        self.snapshots.insert(id, pages);
        Ok(id)
    }

    fn reset(&mut self, branch: BranchId, to: SnapshotId) -> Result<(), Error> {
        self.branch(branch)?;
        let pages = self
            .snapshots
            .get(&to)
            .ok_or(Error::UnknownSnapshot(to))?
            .clone();
        self.branches.insert(branch, pages);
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
        let a = self.branch(a)?;
        let b = self.branch(b)?;
        let mut pages: Vec<PageNo> = a
            .keys()
            .chain(b.keys())
            .copied()
            .filter(|page| a.get(page) != b.get(page))
            .collect();
        pages.sort_unstable();
        pages.dedup();
        Ok(pages)
    }
}

/// A page whose bytes say which page and which write it came from. Fill 0
/// gives an all-zero page.
pub fn page(page: PageNo, fill: u8) -> Page {
    let mut data = [fill; PAGE_SIZE];
    if fill != 0 {
        data[..4].copy_from_slice(&page.to_le_bytes());
    }
    data
}
