//! Stale page caches after a reset (#21).

mod common;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use pando::pagemap::{PAGE_SIZE, PageStore, RadixMap, SnapshotId};
use pando::vfs::{BranchVfs, CommitMethod, Error};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode};

use common::vfs;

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
    raw_reset_serves_stale_pages,
    commit_after_raw_reset_gets_a_fresh_counter,
    counter_alone_leaves_a_stale_schema,
    reset_drops_stale_pages,
    reset_drops_a_stale_schema,
    reset_to_another_branch,
    reset_to_an_empty_snapshot,
    fork_after_reset,
    reset_waits_for_writers,
    readers_keep_their_view_through_a_reset,
    exclusive_mode_commits_get_fresh_counters,
    exclusive_mode_after_reset_to_an_empty_snapshot,
    reset_errors,
);

fn values(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("SELECT v FROM {table} ORDER BY rowid"))?;
    stmt.query_map([], |r| r.get(0))?.collect()
}

fn store_snapshot(vfs: &BranchVfs<RadixMap>, branch: &str) -> SnapshotId {
    let id = vfs.branch_id(branch).unwrap();
    vfs.with_store(|s| s.snapshot(id)).unwrap()
}

/// Resets the branch in the store, past the VFS: what a reset did before
/// #21.
fn raw_reset(vfs: &BranchVfs<RadixMap>, branch: &str, to: SnapshotId) {
    let id = vfs.branch_id(branch).unwrap();
    vfs.with_store(|s| s.reset(id, to)).unwrap();
}

/// Sets the change counter and version-valid-for in page 1 to `counter`,
/// in the store.
fn set_counter(vfs: &BranchVfs<RadixMap>, branch: &str, counter: u32) {
    let id = vfs.branch_id(branch).unwrap();
    vfs.with_store(|s| {
        let mut page: [u8; PAGE_SIZE] = *s.get(id, 1).unwrap().unwrap();
        page[24..28].copy_from_slice(&counter.to_be_bytes());
        page[92..96].copy_from_slice(&counter.to_be_bytes());
        s.put(id, 1, &page).unwrap();
    });
}

/// The bug, shown with a reset that bypasses the VFS. `main` and `other`
/// each commit once from the same state, so page 1 of both has the same
/// change counter, page count and free list, but different rows. After a
/// raw reset of `main` to `other`'s state, connection `a` on `main` finds
/// the header it cached and keeps serving the old rows.
fn raw_reset_serves_stale_pages(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    vfs.fork("main", "other").unwrap();
    w.execute("INSERT INTO t VALUES ('main')", []).unwrap();
    vfs.open("other")
        .unwrap()
        .execute("INSERT INTO t VALUES ('other')", [])
        .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "main"]);

    raw_reset(&vfs, "main", store_snapshot(&vfs, "other"));

    let fresh = vfs.open("main").unwrap();
    assert_eq!(values(&fresh, "t").unwrap(), ["base", "other"]);
    // Stale: `a` still sees the state that the reset threw away.
    assert_eq!(values(&a, "t").unwrap(), ["base", "main"]);
}

/// Before #21, a raw reset to an older snapshot of the same branch also
/// gave stale reads after the next commit: that commit's change counter
/// matched the state `a` had cached. The commit check now catches it even
/// though the reset bypassed the VFS.
fn commit_after_raw_reset_gets_a_fresh_counter(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let s = store_snapshot(&vfs, "main");
    w.execute("INSERT INTO t VALUES ('x')", []).unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "x"]);

    raw_reset(&vfs, "main", s);
    w.execute("INSERT INTO t VALUES ('y')", []).unwrap();
    assert_eq!(fresh(&vfs, "main", "t").unwrap(), ["base", "y"]);
    assert_eq!(values(&a, "t").unwrap(), ["base", "y"]);
}

/// A fresh change counter alone is not enough. The page cache is dropped,
/// but SQLite keeps its parsed schema while the schema cookie (offset 40)
/// is unchanged. The reset sends the cookie back, the next schema change
/// raises it to a value `a` has seen, and `a` runs on a schema that is
/// gone: table `u`'s root page now holds table `v`.
fn counter_alone_leaves_a_stale_schema(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let s = store_snapshot(&vfs, "main");
    w.execute_batch("CREATE TABLE u(v TEXT); INSERT INTO u VALUES ('u row');")
        .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "u").unwrap(), ["u row"]);

    raw_reset(&vfs, "main", s);
    set_counter(&vfs, "main", 1000);
    w.execute_batch("CREATE TABLE v(v TEXT); INSERT INTO v VALUES ('v row');")
        .unwrap();

    let fresh = vfs.open("main").unwrap();
    assert!(values(&fresh, "u").is_err());
    assert_eq!(values(&fresh, "v").unwrap(), ["v row"]);
    // Stale: `a` reads table `v`'s rows as table `u`, and does not know `v`.
    assert_eq!(values(&a, "u").unwrap(), ["v row"]);
    assert!(values(&a, "v").is_err());
}

/// What a fresh connection sees in `table` on `branch`.
fn fresh(vfs: &BranchVfs<RadixMap>, branch: &str, table: &str) -> rusqlite::Result<Vec<String>> {
    values(&vfs.open(branch)?, table)
}

/// The first bug, with [`BranchVfs::reset`].
fn reset_drops_stale_pages(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let s = vfs.snapshot("main").unwrap();
    w.execute("INSERT INTO t VALUES ('x')", []).unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "x"]);

    vfs.reset("main", s).unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base"]);
    w.execute("INSERT INTO t VALUES ('y')", []).unwrap();
    assert_eq!(fresh(&vfs, "main", "t").unwrap(), ["base", "y"]);
    assert_eq!(values(&a, "t").unwrap(), ["base", "y"]);
}

/// The second bug, with [`BranchVfs::reset`].
fn reset_drops_a_stale_schema(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let s = vfs.snapshot("main").unwrap();
    w.execute_batch("CREATE TABLE u(v TEXT); INSERT INTO u VALUES ('u row');")
        .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "u").unwrap(), ["u row"]);

    vfs.reset("main", s).unwrap();
    w.execute_batch("CREATE TABLE v(v TEXT); INSERT INTO v VALUES ('v row');")
        .unwrap();
    assert!(values(&a, "u").is_err());
    assert_eq!(values(&a, "v").unwrap(), ["v row"]);
    assert_eq!(values(&a, "t").unwrap(), ["base"]);
}

/// Two branches reach the same change counter with different rows. A reset
/// to the other branch's snapshot must still look new.
fn reset_to_another_branch(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    vfs.fork("main", "other").unwrap();
    w.execute("INSERT INTO t VALUES ('main')", []).unwrap();
    vfs.open("other")
        .unwrap()
        .execute("INSERT INTO t VALUES ('other')", [])
        .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "main"]);

    let s = vfs.snapshot("other").unwrap();
    vfs.reset("main", s).unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "other"]);
    assert_eq!(fresh(&vfs, "main", "t").unwrap(), ["base", "other"]);
    // Only the header differs from the snapshot's branch.
    let (main, other) = (
        vfs.branch_id("main").unwrap(),
        vfs.branch_id("other").unwrap(),
    );
    assert_eq!(vfs.with_store(|s| s.diff(main, other)).unwrap(), [1]);
    a.execute("INSERT INTO t VALUES ('after')", []).unwrap();
    assert_eq!(fresh(&vfs, "other", "t").unwrap(), ["base", "other"]);
}

/// After a reset to an empty snapshot, SQLite builds a new database whose
/// header counts from zero again. Its first commit can match a state that
/// `a` cached, schema cookie included, so the VFS raises both.
fn reset_to_an_empty_snapshot(method: CommitMethod) {
    let vfs = vfs(method);
    let empty = vfs.snapshot("main").unwrap();
    let w = vfs.open("main").unwrap();
    w.execute_batch("BEGIN; CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('x'); COMMIT;")
        .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["x"]);

    vfs.reset("main", empty).unwrap();
    assert!(values(&a, "t").is_err());
    w.execute_batch("BEGIN; CREATE TABLE u(v TEXT); INSERT INTO u VALUES ('y'); COMMIT;")
        .unwrap();
    assert_eq!(fresh(&vfs, "main", "u").unwrap(), ["y"]);
    assert!(values(&a, "t").is_err());
    assert_eq!(values(&a, "u").unwrap(), ["y"]);
}

/// A fork of a reset branch starts from the reset state, and both go on on
/// their own.
fn fork_after_reset(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let s = vfs.snapshot("main").unwrap();
    w.execute("INSERT INTO t VALUES ('x')", []).unwrap();
    vfs.reset("main", s).unwrap();
    vfs.fork("main", "f").unwrap();
    let a = vfs.open("f").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base"]);
    a.execute("INSERT INTO t VALUES ('f')", []).unwrap();
    w.execute("INSERT INTO t VALUES ('main')", []).unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "f"]);
    assert_eq!(values(&w, "t").unwrap(), ["base", "main"]);

    // The fork resets to the snapshot too, and to the other branch's state.
    vfs.reset("f", s).unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base"]);
    let m = vfs.snapshot("main").unwrap();
    vfs.reset("f", m).unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "main"]);
}

/// A reset waits for the branch's write transaction, not for others.
fn reset_waits_for_writers(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    vfs.fork("main", "other").unwrap();
    let s = vfs.snapshot("main").unwrap();

    w.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES ('x');")
        .unwrap();
    assert_eq!(
        vfs.reset("main", s),
        Err(Error::WriteInProgress("main".into()))
    );
    // Another branch is free.
    vfs.reset("other", s).unwrap();
    w.execute_batch("ROLLBACK").unwrap();
    vfs.reset("main", s).unwrap();

    w.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES ('y');")
        .unwrap();
    assert!(vfs.reset("main", s).is_err());
    w.execute_batch("COMMIT").unwrap();
    assert_eq!(fresh(&vfs, "main", "t").unwrap(), ["base", "y"]);
    vfs.reset("main", s).unwrap();
    assert_eq!(values(&w, "t").unwrap(), ["base"]);
}

/// An open read transaction keeps its state through a reset, cannot write
/// on top of it, and sees the reset when it ends.
fn readers_keep_their_view_through_a_reset(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let s = vfs.snapshot("main").unwrap();
    w.execute("INSERT INTO t VALUES ('x')", []).unwrap();
    let a = vfs.open("main").unwrap();
    a.execute_batch("BEGIN").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "x"]);

    vfs.reset("main", s).unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "x"]);
    assert_eq!(fresh(&vfs, "main", "t").unwrap(), ["base"]);
    let err = a.execute("INSERT INTO t VALUES ('a')", []).unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    a.execute_batch("ROLLBACK").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base"]);
}

/// In `locking_mode=EXCLUSIVE` SQLite raises the change counter only at
/// its first commit. Later commits reach readers with the same counter, so
/// the VFS raises it.
fn exclusive_mode_commits_get_fresh_counters(method: CommitMethod) {
    let vfs = vfs(method);
    let w = vfs.open("main").unwrap();
    w.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base"]);
    w.pragma_update(None, "locking_mode", "EXCLUSIVE").unwrap();
    for (i, v) in ["x", "y", "z"].into_iter().enumerate() {
        w.execute("INSERT INTO t VALUES (?1)", [v]).unwrap();
        // Only batch commits reach the branch while the lock is held.
        if method == CommitMethod::BatchAtomic {
            assert_eq!(values(&a, "t").unwrap().len(), i + 2);
        }
    }
    assert_eq!(values(&w, "t").unwrap(), ["base", "x", "y", "z"]);
    w.pragma_update(None, "locking_mode", "NORMAL").unwrap();
    // NORMAL takes effect at the next unlock.
    values(&w, "t").unwrap();
    assert_eq!(values(&a, "t").unwrap(), ["base", "x", "y", "z"]);
    assert_eq!(fresh(&vfs, "main", "t").unwrap(), ["base", "x", "y", "z"]);
}

/// `locking_mode=EXCLUSIVE` after a reset to an empty snapshot. The
/// exclusive connection's first commit builds a new database with schema
/// cookie 1, and it never rereads page 1 while it holds its lock. If its
/// commits reached the branch one by one, the commit check would raise each
/// cookie above the epoch. They do not: `AtUnlock` commits wait for the
/// unlock anyway, and SQLite 3.55 makes neither the commit that creates the
/// database nor, in exclusive mode, the ones after it a batch commit, so
/// under `BatchAtomic` they all wait for the unlock too and get one stamp.
/// Either way every connection must see what a fresh one sees.
fn exclusive_mode_after_reset_to_an_empty_snapshot(method: CommitMethod) {
    let vfs = vfs(method);
    let empty = vfs.snapshot("main").unwrap();
    let w = vfs.open("main").unwrap();
    w.execute_batch(
        "CREATE TABLE t1(v TEXT); CREATE TABLE t2(v TEXT); CREATE TABLE t3(v TEXT);
         CREATE TABLE t4(v TEXT); INSERT INTO t4 VALUES ('old');",
    )
    .unwrap();
    let a = vfs.open("main").unwrap();
    assert_eq!(values(&a, "t4").unwrap(), ["old"]);

    vfs.reset("main", empty).unwrap();
    w.pragma_update(None, "locking_mode", "EXCLUSIVE").unwrap();
    for i in 1..=6 {
        w.execute_batch(&format!(
            "CREATE TABLE u{i}(v TEXT); INSERT INTO u{i} VALUES ('new {i}');"
        ))
        .unwrap();
        assert_eq!(view(&a).unwrap(), view(&vfs.open("main").unwrap()).unwrap());
    }
    w.pragma_update(None, "locking_mode", "NORMAL").unwrap();
    // NORMAL takes effect at the next unlock.
    values(&w, "u1").unwrap();
    let fresh = view(&vfs.open("main").unwrap()).unwrap();
    assert_eq!(fresh.len(), 6);
    assert_eq!(view(&a).unwrap(), fresh);
    assert_eq!(view(&w).unwrap(), fresh);
}

fn reset_errors(method: CommitMethod) {
    let vfs = vfs(method);
    let s = vfs.snapshot("main").unwrap();
    assert_eq!(
        vfs.reset("nope", s),
        Err(Error::UnknownBranch("nope".into()))
    );
    assert_eq!(
        vfs.snapshot("nope"),
        Err(Error::UnknownBranch("nope".into()))
    );
    let bad = SnapshotId(999);
    assert_eq!(
        vfs.reset("main", bad),
        Err(Error::Store(pando::pagemap::Error::UnknownSnapshot(bad)))
    );
}

/// Random cases each run by default. `PROPTEST_CASES` sets another count;
/// `cargo xtask model` runs 100,000. This test is a seeded loop, not
/// proptest: it reads proptest's variable so that one setting sizes every
/// model test. It runs seeds `0..N`, the same ones each time, and does not
/// shrink a failure.
const DEFAULT_CASES: u64 = 64;
/// Operations in one random case.
const OPS: usize = 40;
const MAX_BRANCHES: usize = 5;
const MAX_CONNS: usize = 6;

/// Mixed random operations on several branches and connections: reads,
/// writes, schema changes, read and write transactions that stay open,
/// commits, rollbacks, snapshots, resets, forks and VACUUM. After each one,
/// every connection must see what a fresh connection on its branch sees,
/// or, inside a read transaction, what it saw when the transaction began.
///
/// `PANDO_STALE_SEED=N` runs only the case with seed `N`, as printed by a
/// failure. Even seeds use [`CommitMethod::AtUnlock`], odd ones
/// [`CommitMethod::BatchAtomic`].
#[test]
fn random_ops_never_read_stale() {
    let env = |name| {
        std::env::var(name)
            .ok()
            .map(|v: String| v.parse::<u64>().unwrap())
    };
    let cases = env("PROPTEST_CASES").unwrap_or(DEFAULT_CASES);
    let seeds = env("PANDO_STALE_SEED").map_or(0..cases, |s| s..s + 1);
    // One thread: SQLite's global mutexes make more threads slower.
    let vfs = [vfs(CommitMethod::AtUnlock), vfs(CommitMethod::BatchAtomic)];
    for seed in seeds {
        let vfs = &vfs[usize::from(seed % 2 == 1)];
        Case::new(vfs, seed).run().unwrap_or_else(|e| panic!("{e}"));
    }
}

/// The random test's checks do fail when a connection reads stale data:
/// here after a reset that bypasses the VFS, as in
/// [`raw_reset_serves_stale_pages`].
#[test]
fn the_random_test_finds_stale_reads() {
    let vfs = vfs(CommitMethod::AtUnlock);
    let mut case = Case::new(&vfs, 7);
    let main = case.branches[0].clone();
    case.conns[0]
        .conn
        .execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    vfs.fork(&main, "other").unwrap();
    case.conns[0]
        .conn
        .execute("INSERT INTO t VALUES ('main')", [])
        .unwrap();
    vfs.open("other")
        .unwrap()
        .execute("INSERT INTO t VALUES ('other')", [])
        .unwrap();
    case.check().unwrap();
    raw_reset(&vfs, &main, store_snapshot(&vfs, "other"));
    let error = case.check().unwrap_err();
    assert_eq!(error, "stale read on conn 0, branch 0");
    case.log.push("an op".into());
    assert!(
        case.report(&error)
            .starts_with("seed 7 (AtUnlock), after 1 ops: stale read")
    );

    // The other checks.
    let busy = || {
        let conn = vfs.open(&main).unwrap();
        conn.busy_timeout(Duration::ZERO).unwrap();
        case.conns[0].conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let busy = conn.execute_batch("BEGIN IMMEDIATE");
        case.conns[0].conn.execute_batch("ROLLBACK").unwrap();
        busy
    };
    assert_eq!(ok_or_busy(busy(), true, "x"), Ok(false));
    assert_eq!(
        ok_or_busy(busy(), false, "x").unwrap_err(),
        "x failed: database is locked"
    );
    assert_eq!(ensure(false, || "no".into()), Err("no".to_owned()));
}

/// splitmix64: small, and the same on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`, which must not be 0.
    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }
}

/// Everything a connection can see: each schema entry, and a hash of each
/// row (rowid included) of each table.
type View = Vec<(String, Vec<u64>)>;

fn view(conn: &Connection) -> rusqlite::Result<View> {
    let mut schema = conn.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY name")?;
    let entries: Vec<(String, String, Option<String>)> = schema
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (kind, name, sql) in entries {
        let mut rows = Vec::new();
        if kind == "table" {
            let mut stmt = conn.prepare(&format!("SELECT rowid, * FROM {name} ORDER BY rowid"))?;
            let columns = stmt.column_count();
            let mut q = stmt.query([])?;
            while let Some(row) = q.next()? {
                let mut hash = DefaultHasher::new();
                for i in 0..columns {
                    // The tables hold only integers and text.
                    match row.get_ref(i)? {
                        ValueRef::Integer(n) => n.hash(&mut hash),
                        other => other.as_bytes().unwrap().hash(&mut hash),
                    }
                }
                rows.push(hash.finish());
            }
        }
        out.push((format!("{kind} {name} {sql:?}"), rows));
    }
    Ok(out)
}

/// `Ok(true)` if the statement worked, `Ok(false)` if it failed as busy
/// while another connection holds a write transaction on the branch.
fn ok_or_busy(
    result: rusqlite::Result<()>,
    other_writer: bool,
    what: &str,
) -> Result<bool, String> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if other_writer && e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
            Ok(false)
        }
        Err(e) => Err(format!("{what} failed: {e}")),
    }
}

/// `Err` with the message unless `ok`.
fn ensure(ok: bool, message: impl FnOnce() -> String) -> Result<(), String> {
    if ok { Ok(()) } else { Err(message()) }
}

enum Tx {
    Idle,
    /// In a read transaction that began with this view.
    Read(View),
    /// In a write transaction.
    Write,
}

struct Client {
    conn: Connection,
    branch: usize,
    tx: Tx,
}

struct Case<'a> {
    vfs: &'a BranchVfs<RadixMap>,
    seed: u64,
    rng: Rng,
    branches: Vec<String>,
    snapshots: Vec<SnapshotId>,
    conns: Vec<Client>,
    tables: u32,
    log: Vec<String>,
}

impl<'a> Case<'a> {
    fn new(vfs: &'a BranchVfs<RadixMap>, seed: u64) -> Self {
        let mut case = Self {
            vfs,
            seed,
            rng: Rng(seed),
            branches: Vec::new(),
            snapshots: Vec::new(),
            conns: Vec::new(),
            tables: 0,
            log: Vec::new(),
        };
        case.add_branch(None);
        case
    }

    /// Adds a branch, empty or forked from `from`, and opens a connection
    /// on it.
    fn add_branch(&mut self, from: Option<usize>) {
        let name = format!("s{}-b{}", self.seed, self.branches.len());
        match from {
            None => self.vfs.create_branch(&name).unwrap(),
            Some(b) => self.vfs.fork(&self.branches[b], &name).unwrap(),
        }
        self.branches.push(name);
        self.open(self.branches.len() - 1);
    }

    fn open(&mut self, branch: usize) {
        let conn = self.vfs.open(&self.branches[branch]).unwrap();
        // A busy branch is an expected outcome here, not something to wait for.
        conn.busy_timeout(Duration::ZERO).unwrap();
        self.conns.push(Client {
            conn,
            branch,
            tx: Tx::Idle,
        });
    }

    /// The message for a failed case: the seed and every operation so far.
    fn report(&self, error: &str) -> String {
        let (seed, method, n, ops) = (
            self.seed,
            self.vfs.method(),
            self.log.len(),
            self.log.join("\n"),
        );
        format!("seed {seed} ({method:?}), after {n} ops: {error}\nops:\n{ops}")
    }

    /// Whether a connection other than `except` holds a write transaction
    /// on `branch`.
    fn writer_on(&self, branch: usize, except: Option<usize>) -> bool {
        let writer = |(i, c): (usize, &Client)| {
            Some(i) != except && c.branch == branch && matches!(c.tx, Tx::Write)
        };
        self.conns.iter().enumerate().any(writer)
    }

    fn run(mut self) -> Result<(), String> {
        for _ in 0..OPS {
            self.step()
                .and_then(|()| self.check())
                .map_err(|e| self.report(&e))?;
        }
        let ids: Vec<_> = self
            .branches
            .iter()
            .map(|b| self.vfs.branch_id(b).unwrap())
            .collect();
        self.conns.clear();
        let snapshots = std::mem::take(&mut self.snapshots);
        self.vfs.with_store(|s| {
            for id in ids {
                s.drop_branch(id).unwrap();
            }
            for id in snapshots {
                s.drop_snapshot(id).unwrap();
            }
        });
        Ok(())
    }

    /// A random SQL write for connection `c`.
    fn random_write(&mut self, c: usize) -> Result<String, String> {
        let list = "SELECT name FROM sqlite_master WHERE type = 'table'";
        let mut stmt = self.conns[c]
            .conn
            .prepare(list)
            .map_err(|e| e.to_string())?;
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .and_then(Iterator::collect)
            .map_err(|e| e.to_string())?;
        if tables.is_empty() || self.rng.below(10) == 0 {
            self.tables += 1;
            return Ok(format!("CREATE TABLE t{}(a INTEGER, b TEXT)", self.tables));
        }
        let t = &tables[self.rng.below(tables.len())];
        let a = self.rng.below(1000);
        Ok(match self.rng.below(12) {
            0 => format!("DROP TABLE {t}"),
            1 => format!("CREATE INDEX IF NOT EXISTS {t}_b ON {t}(b)"),
            2 | 3 => format!("UPDATE {t} SET b = b || 'u' WHERE a % 3 = {}", a % 3),
            4 => format!("DELETE FROM {t} WHERE a % 4 = {}", a % 4),
            _ => {
                // Up to about two pages of text, so rows overflow and
                // tables grow and shrink.
                let b = char::from(b'a' + u8::try_from(a % 26).unwrap())
                    .to_string()
                    .repeat(self.rng.below(9000));
                format!("INSERT INTO {t}(a, b) VALUES ({a}, '{b}')")
            }
        })
    }

    fn step(&mut self) -> Result<(), String> {
        let c = self.rng.below(self.conns.len());
        let branch = self.conns[c].branch;
        let other_writer = self.writer_on(branch, Some(c));
        let idle = matches!(self.conns[c].tx, Tx::Idle);
        match self.rng.below(100) {
            0..30 if !matches!(self.conns[c].tx, Tx::Read(_)) => {
                let sql = self.random_write(c)?;
                self.log.push(format!("conn {c} on {branch}: {sql:.60}"));
                ok_or_busy(
                    self.conns[c].conn.execute_batch(&sql),
                    other_writer,
                    "write",
                )?;
            }
            30..38 if idle => {
                self.log.push(format!("conn {c} on {branch}: BEGIN (read)"));
                let conn = &self.conns[c].conn;
                let seen = conn.execute_batch("BEGIN").and_then(|()| view(conn));
                self.conns[c].tx =
                    Tx::Read(seen.map_err(|e| format!("read transaction failed: {e}"))?);
            }
            38..46 if idle => {
                self.log
                    .push(format!("conn {c} on {branch}: BEGIN IMMEDIATE"));
                let begun = self.conns[c].conn.execute_batch("BEGIN IMMEDIATE");
                if ok_or_busy(begun, other_writer, "BEGIN IMMEDIATE")? {
                    self.conns[c].tx = Tx::Write;
                }
            }
            46..58 if !idle => {
                let end = match self.conns[c].tx {
                    Tx::Write if self.rng.below(2) == 0 => "ROLLBACK",
                    _ => "COMMIT",
                };
                self.log.push(format!("conn {c} on {branch}: {end}"));
                ok_or_busy(self.conns[c].conn.execute_batch(end), false, end)?;
                self.conns[c].tx = Tx::Idle;
            }
            58..65 => {
                let b = self.rng.below(self.branches.len());
                self.log
                    .push(format!("snapshot {b} -> {}", self.snapshots.len()));
                self.snapshots
                    .push(self.vfs.snapshot(&self.branches[b]).unwrap());
            }
            65..80 if !self.snapshots.is_empty() => {
                let b = self.rng.below(self.branches.len());
                let s = self.rng.below(self.snapshots.len());
                self.log.push(format!("reset {b} to snapshot {s}"));
                let result = self.vfs.reset(&self.branches[b], self.snapshots[s]);
                let writer = self.writer_on(b, None);
                let expected = matches!(
                    (&result, writer),
                    (Ok(()), false) | (Err(Error::WriteInProgress(_)), true)
                );
                ensure(expected, || {
                    format!("reset gave {result:?}, writer open: {writer}")
                })?;
            }
            80..86 if self.branches.len() < MAX_BRANCHES => {
                self.log
                    .push(format!("fork {branch} -> {}", self.branches.len()));
                self.add_branch(Some(branch));
            }
            86..93 if self.conns.len() < MAX_CONNS => {
                let b = self.rng.below(self.branches.len());
                self.log
                    .push(format!("open conn {} on {b}", self.conns.len()));
                self.open(b);
            }
            93..97 if idle && self.conns.len() > 1 => {
                self.log.push(format!("close conn {c}"));
                self.conns.remove(c);
            }
            97.. if idle => {
                self.log.push(format!("conn {c} on {branch}: VACUUM"));
                ok_or_busy(
                    self.conns[c].conn.execute_batch("VACUUM"),
                    other_writer,
                    "VACUUM",
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Compares what each connection sees with what it should see.
    fn check(&self) -> Result<(), String> {
        let mut fresh = Vec::new();
        for b in &self.branches {
            let conn = self.vfs.open(b).unwrap();
            fresh.push(view(&conn).map_err(|e| format!("fresh read failed: {e}"))?);
        }
        for (i, c) in self.conns.iter().enumerate() {
            let expected = match &c.tx {
                Tx::Idle => &fresh[c.branch],
                Tx::Read(v) => v,
                Tx::Write => continue,
            };
            let seen = view(&c.conn).map_err(|e| format!("read on conn {i} failed: {e}"))?;
            ensure(seen == *expected, || {
                format!("stale read on conn {i}, branch {}", c.branch)
            })?;
        }
        Ok(())
    }
}
