//! SQLite through the branch VFS. Every test runs under both commit methods.

mod common;

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use pando::pagemap::{PageStore, RadixMap};
use pando::vfs::{BranchVfs, CommitMethod, Error, Stats};
use rusqlite::{Connection, ErrorCode, params};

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
    crud,
    rollback,
    rollback_after_spill,
    big_transaction,
    reader_sees_its_snapshot_while_writer_commits,
    stale_reader_cannot_write,
    one_writer_per_branch,
    forks_diverge,
    fork_sees_committed_data_only,
    reopen_sees_committed_data,
    file_size_matches_store,
    concurrent_readers_see_whole_commits,
    commits_take_the_chosen_path,
    schema_change_and_vacuum,
);

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn integrity(conn: &Connection) {
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(result, "ok");
}

fn crud(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(page_size, 4096);
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT NOT NULL, n INT);
         CREATE INDEX t_name ON t(name);",
    )
    .unwrap();
    for i in 0..100 {
        conn.execute(
            "INSERT INTO t(name, n) VALUES (?1, ?2)",
            params![format!("row {i}"), i],
        )
        .unwrap();
    }
    assert_eq!(count(&conn, "t"), 100);
    let n: i64 = conn
        .query_row("SELECT n FROM t WHERE name = 'row 42'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 42);
    conn.execute("UPDATE t SET n = n * 2 WHERE n < 10", [])
        .unwrap();
    let sum: i64 = conn
        .query_row("SELECT sum(n) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sum, (0..100).sum::<i64>() + (0..10).sum::<i64>());
    conn.execute("DELETE FROM t WHERE n % 2 = 1", []).unwrap();
    assert_eq!(count(&conn, "t"), 55);
    integrity(&conn);
}

fn rollback(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1), (2);")
        .unwrap();
    vfs.fork("main", "before").unwrap();
    conn.execute_batch("BEGIN; INSERT INTO t VALUES (3); DELETE FROM t WHERE x = 1;")
        .unwrap();
    assert_eq!(count(&conn, "t"), 2);
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(count(&conn, "t"), 2);
    let xs: Vec<i64> = conn
        .prepare("SELECT x FROM t ORDER BY x")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(xs, [1, 2]);
    integrity(&conn);
    // Nothing reached the branch.
    let (a, b) = (
        vfs.branch_id("main").unwrap(),
        vfs.branch_id("before").unwrap(),
    );
    assert_eq!(vfs.with_store(|s| s.diff(a, b)).unwrap(), Vec::<u32>::new());
}

/// A transaction larger than the page cache writes pages to the file
/// before it ends. ROLLBACK then writes the old pages back from the journal.
fn rollback_after_spill(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    conn.execute_batch(
        "PRAGMA cache_size = 10;
         CREATE TABLE t(x, pad);
         INSERT INTO t VALUES (1, zeroblob(100));",
    )
    .unwrap();
    vfs.fork("main", "before").unwrap();
    conn.execute_batch(
        "BEGIN;
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 2000)
         INSERT INTO t SELECT i, zeroblob(500) FROM c;
         UPDATE t SET pad = zeroblob(200) WHERE x = 1;",
    )
    .unwrap();
    // Readers on another connection still see the old state.
    let other = vfs.open("main").unwrap();
    assert_eq!(count(&other, "t"), 1);
    conn.execute_batch("ROLLBACK").unwrap();
    assert_eq!(count(&conn, "t"), 1);
    integrity(&conn);
    integrity(&other);
    let (a, b) = (
        vfs.branch_id("main").unwrap(),
        vfs.branch_id("before").unwrap(),
    );
    // Pages written back with their old content are skipped, and pages past
    // the old end are cut off, so the branch is unchanged.
    assert_eq!(vfs.with_store(|s| s.diff(a, b)).unwrap(), Vec::<u32>::new());
}

/// A transaction larger than the page cache that commits.
fn big_transaction(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    conn.execute_batch(
        "PRAGMA cache_size = 10;
         CREATE TABLE t(x, pad);
         INSERT INTO t VALUES (0, 'x');
         BEGIN;
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 3000)
         INSERT INTO t SELECT i, zeroblob(500) FROM c;
         COMMIT;",
    )
    .unwrap();
    assert_eq!(count(&conn, "t"), 3001);
    integrity(&conn);
    let other = vfs.open("main").unwrap();
    assert_eq!(count(&other, "t"), 3001);
    integrity(&other);
}

fn reader_sees_its_snapshot_while_writer_commits(method: CommitMethod) {
    let vfs = vfs(method);
    let writer = vfs.open("main").unwrap();
    writer
        .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
        .unwrap();
    let reader = vfs.open("main").unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(count(&reader, "t"), 1);

    // In plain SQLite (rollback journal) this commit would wait for the
    // reader's SHARED lock. Here it does not.
    writer.execute("INSERT INTO t VALUES (2)", []).unwrap();
    writer
        .execute_batch("BEGIN; INSERT INTO t VALUES (3); UPDATE t SET x = x + 10; COMMIT;")
        .unwrap();
    assert_eq!(count(&writer, "t"), 3);

    // The reader still sees the state it started with.
    assert_eq!(count(&reader, "t"), 1);
    let x: i64 = reader
        .query_row("SELECT x FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(x, 1);
    reader.execute_batch("COMMIT").unwrap();

    // A new read transaction sees the commits.
    assert_eq!(count(&reader, "t"), 3);
    let sum: i64 = reader
        .query_row("SELECT sum(x) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sum, 36);
    integrity(&reader);
}

/// A reader whose snapshot is out of date cannot start writing: its reads
/// would not match the branch.
fn stale_reader_cannot_write(method: CommitMethod) {
    let vfs = vfs(method);
    let writer = vfs.open("main").unwrap();
    writer
        .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
        .unwrap();
    let reader = vfs.open("main").unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(count(&reader, "t"), 1);
    writer.execute("INSERT INTO t VALUES (2)", []).unwrap();
    let err = reader.execute("INSERT INTO t VALUES (3)", []).unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    reader.execute_batch("ROLLBACK").unwrap();
    // After the read transaction ends it can write.
    reader.execute("INSERT INTO t VALUES (3)", []).unwrap();
    assert_eq!(count(&writer, "t"), 3);
}

fn one_writer_per_branch(method: CommitMethod) {
    let vfs = vfs(method);
    let a = vfs.open("main").unwrap();
    a.execute_batch("CREATE TABLE t(x)").unwrap();
    let b = vfs.open("main").unwrap();
    // Fail at once instead of retrying for rusqlite's default 5 seconds.
    b.busy_timeout(Duration::ZERO).unwrap();
    a.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (1);")
        .unwrap();
    let err = b.execute_batch("BEGIN IMMEDIATE").unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    // Reading is fine, and does not see the uncommitted row.
    assert_eq!(count(&b, "t"), 0);
    a.execute_batch("COMMIT").unwrap();
    b.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (2); COMMIT;")
        .unwrap();
    assert_eq!(count(&a, "t"), 2);

    // Another branch has its own writer.
    vfs.fork("main", "other").unwrap();
    let c = vfs.open("other").unwrap();
    a.execute_batch("BEGIN IMMEDIATE").unwrap();
    c.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (3); COMMIT;")
        .unwrap();
    a.execute_batch("COMMIT").unwrap();
}

fn forks_diverge(method: CommitMethod) {
    let vfs = vfs(method);
    let main = vfs.open("main").unwrap();
    main.execute_batch("CREATE TABLE t(x TEXT); INSERT INTO t VALUES ('base');")
        .unwrap();
    vfs.fork("main", "a").unwrap();
    vfs.fork("a", "b").unwrap();
    let a = vfs.open("a").unwrap();
    let b = vfs.open("b").unwrap();
    a.execute_batch("INSERT INTO t VALUES ('a'); CREATE TABLE only_a(y);")
        .unwrap();
    b.execute_batch("UPDATE t SET x = 'b'; DELETE FROM t WHERE x = 'nothing';")
        .unwrap();
    main.execute("INSERT INTO t VALUES ('main')", []).unwrap();

    let rows = |conn: &Connection| -> Vec<String> {
        conn.prepare("SELECT x FROM t ORDER BY x")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(rows(&main), ["base", "main"]);
    assert_eq!(rows(&a), ["a", "base"]);
    assert_eq!(rows(&b), ["b"]);
    let tables = |conn: &Connection| count(conn, "sqlite_schema");
    assert_eq!((tables(&main), tables(&a), tables(&b)), (1, 2, 1));
    for conn in [&main, &a, &b] {
        integrity(conn);
    }
    let ids = ["main", "a", "b"].map(|n| vfs.branch_id(n).unwrap());
    vfs.with_store(|s| {
        assert_ne!(s.diff(ids[0], ids[1]).unwrap(), Vec::<u32>::new());
        assert_ne!(s.diff(ids[1], ids[2]).unwrap(), Vec::<u32>::new());
    });
}

fn fork_sees_committed_data_only(method: CommitMethod) {
    let vfs = vfs(method);
    let main = vfs.open("main").unwrap();
    main.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
        .unwrap();
    main.execute_batch("BEGIN; INSERT INTO t VALUES (2);")
        .unwrap();
    vfs.fork("main", "mid").unwrap();
    main.execute_batch("COMMIT").unwrap();
    vfs.fork("main", "after").unwrap();
    assert_eq!(count(&vfs.open("mid").unwrap(), "t"), 1);
    assert_eq!(count(&vfs.open("after").unwrap(), "t"), 2);
    assert_eq!(
        vfs.fork("main", "after"),
        Err(Error::BranchExists("after".into()))
    );
    assert_eq!(
        vfs.fork("nope", "x"),
        Err(Error::UnknownBranch("nope".into()))
    );
}

fn reopen_sees_committed_data(method: CommitMethod) {
    let vfs = vfs(method);
    {
        let conn = vfs.open("main").unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1), (2);")
            .unwrap();
        // Closed with a transaction open: its writes are dropped.
        conn.execute_batch("BEGIN; INSERT INTO t VALUES (3);")
            .unwrap();
    }
    let conn = vfs.open("main").unwrap();
    assert_eq!(count(&conn, "t"), 2);
    integrity(&conn);
    // The closed connection left no lock behind.
    conn.execute("INSERT INTO t VALUES (4)", []).unwrap();
    let err = vfs.open("missing").unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(ErrorCode::CannotOpen));
}

fn file_size_matches_store(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    conn.execute_batch(
        "CREATE TABLE t(x);
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 500)
         INSERT INTO t SELECT zeroblob(1000) FROM c;",
    )
    .unwrap();
    let pages: u32 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let id = vfs.branch_id("main").unwrap();
    assert_eq!(vfs.with_store(|s| s.len(id)).unwrap(), pages);
    // The file shrinks after the rows go and the file is vacuumed.
    conn.execute_batch("DELETE FROM t; VACUUM;").unwrap();
    let after: u32 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    assert!(after < pages);
    assert_eq!(vfs.with_store(|s| s.len(id)).unwrap(), after);
    integrity(&conn);
}

/// Writer threads move value between rows in transactions; reader threads
/// check that the total never changes, so they never see half a commit.
fn concurrent_readers_see_whole_commits(method: CommitMethod) {
    const READERS: usize = 3;
    let vfs = vfs(method);
    let setup = vfs.open("main").unwrap();
    setup
        .execute_batch(
            "CREATE TABLE acct(id INTEGER PRIMARY KEY, bal INT);
             WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 50)
             INSERT INTO acct SELECT i, 100 FROM c;",
        )
        .unwrap();
    let start = Arc::new(Barrier::new(READERS + 1));
    let writer = {
        let vfs = vfs.clone();
        let start = Arc::clone(&start);
        thread::spawn(move || {
            let conn = vfs.open("main").unwrap();
            start.wait();
            for i in 0..200_i64 {
                let from = i % 50 + 1;
                let to = (i * 7) % 50 + 1;
                conn.execute_batch(&format!(
                    "BEGIN IMMEDIATE;
                     UPDATE acct SET bal = bal - 3 WHERE id = {from};
                     UPDATE acct SET bal = bal + 3 WHERE id = {to};
                     COMMIT;"
                ))
                .unwrap();
            }
        })
    };
    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let vfs = vfs.clone();
            let start = Arc::clone(&start);
            thread::spawn(move || {
                let conn = vfs.open("main").unwrap();
                start.wait();
                for _ in 0..200 {
                    let total: i64 = conn
                        .query_row("SELECT sum(bal) FROM acct", [], |r| r.get(0))
                        .unwrap();
                    assert_eq!(total, 5000);
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
    let total: i64 = setup
        .query_row("SELECT sum(bal) FROM acct", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total, 5000);
    integrity(&setup);
}

/// The method switch decides which path commits take.
fn commits_take_the_chosen_path(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    // The first commit on an empty database never uses a batch.
    conn.execute_batch("CREATE TABLE t(x)").unwrap();
    let first = vfs.stats();
    assert_eq!(
        first,
        Stats {
            batch_commits: 0,
            batch_rollbacks: 0,
            unlock_commits: 1
        }
    );
    for i in 0..10 {
        conn.execute("INSERT INTO t VALUES (?1)", [i]).unwrap();
    }
    let stats = vfs.stats();
    match method {
        CommitMethod::AtUnlock => assert_eq!(stats.unlock_commits, 11),
        CommitMethod::BatchAtomic => {
            assert_eq!(stats.batch_commits, 10);
            assert_eq!(stats.unlock_commits, 1);
        }
    }
    assert_eq!(stats.batch_rollbacks, 0);
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    let expected = match method {
        CommitMethod::AtUnlock => "memory",
        CommitMethod::BatchAtomic => "delete",
    };
    assert_eq!(mode, expected);
}

fn schema_change_and_vacuum(method: CommitMethod) {
    let vfs = vfs(method);
    let conn = vfs.open("main").unwrap();
    conn.execute_batch(
        "CREATE TABLE t(a, b);
         INSERT INTO t VALUES (1, 2), (3, 4);
         ALTER TABLE t ADD COLUMN c DEFAULT 9;
         CREATE VIEW v AS SELECT a + b + c AS s FROM t;
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET c = 0 WHERE rowid = new.rowid; END;
         INSERT INTO t(a, b) VALUES (5, 6);
         CREATE TEMP TABLE scratch(x);
         INSERT INTO scratch SELECT s FROM v;
         VACUUM;",
    )
    .unwrap();
    let sums: Vec<i64> = conn
        .prepare("SELECT x FROM scratch ORDER BY x")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(sums, [11, 12, 16]);
    integrity(&conn);
}

#[test]
fn sqlite_is_built_with_batch_atomic_write() {
    let conn = Connection::open_in_memory().unwrap();
    let options: Vec<String> = conn
        .prepare("PRAGMA compile_options")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        options.iter().any(|o| o == "ENABLE_BATCH_ATOMIC_WRITE"),
        "{options:?}"
    );
}

#[test]
fn registration_and_branch_errors() {
    let vfs = common::vfs(CommitMethod::AtUnlock);
    assert_eq!(vfs.method(), CommitMethod::AtUnlock);
    assert_eq!(
        vfs.create_branch("main"),
        Err(Error::BranchExists("main".into()))
    );
    assert_eq!(
        vfs.branch_id("nope"),
        Err(Error::UnknownBranch("nope".into()))
    );
    let again = BranchVfs::register(vfs.name(), RadixMap::new(), CommitMethod::AtUnlock);
    assert_eq!(again.err(), Some(Error::NameTaken(vfs.name().to_owned())));
    assert!(matches!(
        BranchVfs::register("bad\0name", RadixMap::new(), CommitMethod::AtUnlock),
        Err(Error::Register(_))
    ));
    assert_eq!(
        Error::UnknownBranch("x".into()).to_string(),
        "no branch is named \"x\""
    );
}
