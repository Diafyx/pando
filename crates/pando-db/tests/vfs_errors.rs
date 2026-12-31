//! The branch VFS when the page store fails: SQLite gets an IO error, the
//! branch keeps its last committed state, and later calls work again.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use pando::pagemap::{BranchId, Error, Page, PageNo, PageStore, RadixMap, SnapshotId};
use pando::vfs::{BranchVfs, CommitMethod, Stats};
use rusqlite::{Connection, ErrorCode};

/// A page store call that can be made to fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Fork,
    Get,
    Put,
    Len,
    Truncate,
    DropBranch,
}

/// The calls to fail, each once. Shared by a test and its store.
#[derive(Clone, Default)]
struct Faults(Arc<Mutex<Vec<Op>>>);

impl Faults {
    fn fail(&self, op: Op) {
        self.0.lock().unwrap().push(op);
    }

    /// Whether this call fails. Uses up the planned failure.
    fn hit(&self, op: Op) -> bool {
        let mut planned = self.0.lock().unwrap();
        let found = planned.iter().position(|&p| p == op);
        found.map(|i| planned.remove(i)).is_some()
    }

    fn pending(&self) -> Vec<Op> {
        self.0.lock().unwrap().clone()
    }
}

/// A [`RadixMap`] whose calls fail when [`Faults`] says so.
struct FailingStore {
    inner: RadixMap,
    faults: Faults,
}

impl FailingStore {
    fn check(&self, op: Op, branch: BranchId) -> Result<(), Error> {
        if self.faults.hit(op) {
            return Err(Error::UnknownBranch(branch));
        }
        Ok(())
    }
}

impl PageStore for FailingStore {
    fn create_branch(&mut self) -> BranchId {
        self.inner.create_branch()
    }
    fn fork(&mut self, from: BranchId) -> Result<BranchId, Error> {
        self.check(Op::Fork, from)?;
        self.inner.fork(from)
    }
    fn get(&self, branch: BranchId, page: PageNo) -> Result<Option<&Page>, Error> {
        self.check(Op::Get, branch)?;
        self.inner.get(branch, page)
    }
    fn put(&mut self, branch: BranchId, page: PageNo, data: &Page) -> Result<(), Error> {
        self.check(Op::Put, branch)?;
        self.inner.put(branch, page, data)
    }
    fn len(&self, branch: BranchId) -> Result<PageNo, Error> {
        self.check(Op::Len, branch)?;
        self.inner.len(branch)
    }
    fn truncate(&mut self, branch: BranchId, pages: PageNo) -> Result<(), Error> {
        self.check(Op::Truncate, branch)?;
        self.inner.truncate(branch, pages)
    }
    fn snapshot(&mut self, branch: BranchId) -> Result<SnapshotId, Error> {
        self.inner.snapshot(branch)
    }
    fn reset(&mut self, branch: BranchId, to: SnapshotId) -> Result<(), Error> {
        self.inner.reset(branch, to)
    }
    fn drop_branch(&mut self, branch: BranchId) -> Result<(), Error> {
        self.check(Op::DropBranch, branch)?;
        self.inner.drop_branch(branch)
    }
    fn drop_snapshot(&mut self, snapshot: SnapshotId) -> Result<(), Error> {
        self.inner.drop_snapshot(snapshot)
    }
    fn diff(&self, a: BranchId, b: BranchId) -> Result<Vec<PageNo>, Error> {
        self.inner.diff(a, b)
    }
}

/// A VFS on a failing store, with branch `main` holding table `t` with the
/// rows 1 to 3.
fn setup(method: CommitMethod) -> (BranchVfs<FailingStore>, Faults, Connection) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!("pando-errors-{}-{n}", std::process::id());
    let faults = Faults::default();
    let store = FailingStore {
        inner: RadixMap::new(),
        faults: faults.clone(),
    };
    let vfs = BranchVfs::register(&name, store, method).unwrap();
    vfs.create_branch("main").unwrap();
    let conn = vfs.open("main").unwrap();
    conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1), (2), (3);")
        .unwrap();
    (vfs, faults, conn)
}

fn sum(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT sum(x) FROM t", [], |r| r.get(0))
}

fn integrity(conn: &Connection) {
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(result, "ok");
}

fn is_io_error(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(ErrorCode::SystemIoFailure)
}

/// Runs each named test function once per commit method.
macro_rules! both_methods {
    ($($name:ident),* $(,)?) => {
        mod at_unlock {
            $(#[test] fn $name() { super::$name(pando::vfs::CommitMethod::AtUnlock) })*
        }
        mod batch_atomic {
            $(#[test] fn $name() { super::$name(pando::vfs::CommitMethod::BatchAtomic) })*
        }
    };
}

both_methods!(
    a_failed_read_is_an_io_error,
    a_failed_pin_is_an_io_error,
    a_failed_unpin_leaves_the_branch_usable,
    a_failed_commit_leaves_the_branch_unchanged,
    a_failed_truncate_is_an_io_error,
    the_test_store_passes_other_calls_on,
);

fn a_failed_read_is_an_io_error(method: CommitMethod) {
    let (vfs, faults, _conn) = setup(method);
    // A new connection has an empty cache, so it reads the store.
    let reader = vfs.open("main").unwrap();
    faults.fail(Op::Get);
    assert!(is_io_error(&sum(&reader).unwrap_err()));
    assert_eq!(sum(&reader).unwrap(), 6);
    let other = vfs.open("main").unwrap();
    faults.fail(Op::Len);
    assert!(is_io_error(&sum(&other).unwrap_err()));
    assert_eq!(sum(&other).unwrap(), 6);
}

fn a_failed_pin_is_an_io_error(method: CommitMethod) {
    let (_vfs, faults, conn) = setup(method);
    faults.fail(Op::Fork);
    assert!(is_io_error(&sum(&conn).unwrap_err()));
    assert_eq!(sum(&conn).unwrap(), 6);
}

fn a_failed_unpin_leaves_the_branch_usable(method: CommitMethod) {
    let (vfs, faults, conn) = setup(method);
    faults.fail(Op::DropBranch);
    // SQLite ignores a failed unlock at the end of a read.
    assert_eq!(sum(&conn).unwrap(), 6);
    assert_eq!(faults.pending(), []);
    conn.execute("INSERT INTO t VALUES (4)", []).unwrap();
    assert_eq!(sum(&vfs.open("main").unwrap()).unwrap(), 10);
    integrity(&conn);
}

/// The first change to the store in a commit fails. The commit reports an
/// IO error and nothing reaches the branch.
fn a_failed_commit_leaves_the_branch_unchanged(method: CommitMethod) {
    let (vfs, faults, conn) = setup(method);
    vfs.fork("main", "before").unwrap();
    faults.fail(Op::Put);
    let result = conn.execute("INSERT INTO t VALUES (4)", []);
    match method {
        // Commit at unlock: the error reaches the caller.
        CommitMethod::AtUnlock => assert!(is_io_error(&result.unwrap_err())),
        // A failed batch: SQLite rolls it back and commits again with a
        // journal, at unlock, which works. The one batch commit is the
        // INSERT in `setup`.
        CommitMethod::BatchAtomic => {
            result.unwrap();
            assert_eq!(
                vfs.stats(),
                Stats {
                    batch_commits: 1,
                    batch_rollbacks: 1,
                    unlock_commits: 2,
                }
            );
        }
    }
    assert_eq!(faults.pending(), []);
    let fresh = vfs.open("main").unwrap();
    let expected = match method {
        CommitMethod::AtUnlock => {
            let (a, b) = (
                vfs.branch_id("main").unwrap(),
                vfs.branch_id("before").unwrap(),
            );
            assert_eq!(vfs.with_store(|s| s.diff(a, b)).unwrap(), Vec::<u32>::new());
            6
        }
        CommitMethod::BatchAtomic => 10,
    };
    assert_eq!(sum(&fresh).unwrap(), expected);
    assert_eq!(sum(&conn).unwrap(), expected);
    integrity(&fresh);
    integrity(&conn);
    // Later commits work.
    conn.execute("INSERT INTO t VALUES (100)", []).unwrap();
    assert_eq!(sum(&fresh).unwrap(), expected + 100);
}

/// A commit that shrinks the file. The truncate is its first change to the
/// store, and it fails.
fn a_failed_truncate_is_an_io_error(method: CommitMethod) {
    let (vfs, faults, conn) = setup(method);
    conn.execute_batch(
        "CREATE TABLE big(x);
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 50)
         INSERT INTO big SELECT zeroblob(2000) FROM c;
         DROP TABLE big;",
    )
    .unwrap();
    vfs.fork("main", "before").unwrap();
    let id = vfs.branch_id("main").unwrap();
    let pages = vfs.with_store(|s| s.len(id)).unwrap();
    let batches = vfs.stats().batch_commits;
    faults.fail(Op::Truncate);
    let err = conn.execute_batch("VACUUM").unwrap_err();
    assert!(is_io_error(&err));
    assert_eq!(faults.pending(), []);
    assert_eq!(vfs.with_store(|s| s.len(id)).unwrap(), pages);
    let before = vfs.branch_id("before").unwrap();
    let diff = vfs.with_store(|s| s.diff(id, before)).unwrap();
    match method {
        CommitMethod::AtUnlock => assert_eq!(diff, Vec::<u32>::new()),
        // The batch commits the new pages. SQLite truncates the file after
        // the batch, and that commits at unlock, which fails. Readers see
        // the new database: SQLite ignores pages past the page count in
        // the header. This is the split commit described in REPORT.md.
        CommitMethod::BatchAtomic => {
            assert_eq!(vfs.stats().batch_commits, batches + 1);
            assert_ne!(diff, Vec::<u32>::new());
        }
    }
    let fresh = vfs.open("main").unwrap();
    assert_eq!(sum(&fresh).unwrap(), 6);
    integrity(&fresh);
    integrity(&conn);
    // The next VACUUM shrinks the file.
    conn.execute_batch("VACUUM").unwrap();
    assert!(vfs.with_store(|s| s.len(id)).unwrap() < pages);
    integrity(&vfs.open("main").unwrap());
}

/// The store calls the VFS does not make.
fn the_test_store_passes_other_calls_on(method: CommitMethod) {
    let (vfs, _faults, _conn) = setup(method);
    let id = vfs.branch_id("main").unwrap();
    vfs.with_store(|s| {
        let snap = s.snapshot(id).unwrap();
        s.truncate(id, 0).unwrap();
        s.reset(id, snap).unwrap();
        s.drop_snapshot(snap).unwrap();
        assert!(s.len(id).unwrap() > 0);
    });
}
