//! Helpers shared by the VFS tests.

use std::sync::atomic::{AtomicU32, Ordering};

use pando::pagemap::RadixMap;
use pando::vfs::{BranchVfs, CommitMethod};

/// A new VFS with a unique name and one empty branch, `main`.
pub fn vfs(method: CommitMethod) -> BranchVfs<RadixMap> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("pando-test-{}-{n}", std::process::id());
    let vfs = BranchVfs::register(&name, RadixMap::new(), method).unwrap();
    vfs.create_branch("main").unwrap();
    vfs
}
