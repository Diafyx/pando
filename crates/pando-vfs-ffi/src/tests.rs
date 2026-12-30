//! Tests of the glue: SQL through a small in-memory VFS, and every callback
//! called directly, error paths and panics included.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags as SqlFlags};

use super::*;

/// What the next call of one method does instead of its work.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Fail with this code.
    Fail(i32),
    /// Panic.
    Panic,
    /// For `size`: report a size too large for SQLite.
    Huge,
}

/// One planned [`Action`], shared by a VFS and its files.
#[derive(Clone, Default)]
struct Plan(Arc<Mutex<Option<(&'static str, Action)>>>);

impl Plan {
    fn set(&self, call: &'static str, action: Action) {
        *self.0.lock().unwrap() = Some((call, action));
    }

    /// Runs the plan if it is for `call`. `Ok(true)` means [`Action::Huge`].
    fn check(&self, call: &str) -> Result<bool> {
        let mut plan = self.0.lock().unwrap();
        let Some((planned, action)) = *plan else {
            return Ok(false);
        };
        if planned != call {
            return Ok(false);
        }
        *plan = None;
        drop(plan);
        match action {
            Action::Fail(code) => Err(code),
            Action::Panic => panic!("planned panic in {call}"),
            Action::Huge => Ok(true),
        }
    }
}

type Data = Arc<Mutex<Vec<u8>>>;
/// The pragmas files handled, with their arguments.
type Pragmas = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Files in memory, by name.
#[derive(Default)]
struct MemVfs {
    files: Mutex<HashMap<String, Data>>,
    plan: Plan,
    /// The last pragma a file handled, with its argument.
    pragmas: Pragmas,
}

struct MemFile {
    data: Data,
    plan: Plan,
    pragmas: Pragmas,
}

impl Vfs for MemVfs {
    type File = MemFile;

    fn open(&self, name: Option<&str>, _flags: OpenFlags) -> Result<MemFile> {
        self.plan.check("open")?;
        let data = match name {
            Some(name) => Arc::clone(
                self.files
                    .lock()
                    .unwrap()
                    .entry(name.to_owned())
                    .or_default(),
            ),
            None => Data::default(),
        };
        Ok(MemFile {
            data,
            plan: self.plan.clone(),
            pragmas: Arc::clone(&self.pragmas),
        })
    }

    fn delete(&self, name: &str) -> Result<()> {
        self.plan.check("delete")?;
        self.files.lock().unwrap().remove(name);
        Ok(())
    }

    fn access(&self, name: &str, _access: Access) -> Result<bool> {
        self.plan.check("access")?;
        Ok(self.files.lock().unwrap().contains_key(name))
    }

    fn full_pathname(&self, name: &str) -> Result<String> {
        self.plan.check("full_pathname")?;
        Ok(if name == "zero" {
            "a\0b".to_owned()
        } else {
            name.to_owned()
        })
    }
}

impl File for MemFile {
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.plan.check("read")?;
        let data = self.data.lock().unwrap();
        let start = usize::try_from(offset).unwrap().min(data.len());
        let n = (data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        self.plan.check("write")?;
        let mut data = self.data.lock().unwrap();
        let start = usize::try_from(offset).unwrap();
        let end = start + bytes.len();
        if data.len() < end {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(bytes);
        Ok(())
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        self.plan.check("truncate")?;
        self.data
            .lock()
            .unwrap()
            .truncate(usize::try_from(size).unwrap());
        Ok(())
    }

    fn size(&mut self) -> Result<u64> {
        if self.plan.check("size")? {
            return Ok(u64::MAX);
        }
        Ok(self.data.lock().unwrap().len() as u64)
    }

    fn lock(&mut self, _level: LockLevel) -> Result<()> {
        self.plan.check("lock")?;
        Ok(())
    }

    fn unlock(&mut self, _level: LockLevel) -> Result<()> {
        self.plan.check("unlock")?;
        Ok(())
    }

    fn check_reserved_lock(&mut self) -> Result<bool> {
        self.plan.check("check_reserved_lock")?;
        Ok(true)
    }

    fn file_control(&mut self, control: FileControl<'_>) -> Result<()> {
        self.plan.check("file_control")?;
        match control {
            FileControl::Pragma { name, arg } if name.starts_with("mem_") => {
                self.pragmas
                    .lock()
                    .unwrap()
                    .push((name.to_owned(), arg.map(str::to_owned)));
                Ok(())
            }
            FileControl::BeginAtomicWrite
            | FileControl::CommitAtomicWrite
            | FileControl::RollbackAtomicWrite => Ok(()),
            _ => Err(ffi::SQLITE_NOTFOUND),
        }
    }

    fn sector_size(&mut self) -> i32 {
        self.plan.check("sector_size").unwrap();
        512
    }

    fn device_characteristics(&mut self) -> i32 {
        self.plan.check("device_characteristics").unwrap();
        ffi::SQLITE_IOCAP_ATOMIC
    }

    fn close(&mut self) -> Result<()> {
        self.plan.check("close")?;
        Ok(())
    }
}

/// A file with only the required methods, to run the trait's defaults.
struct Plain;

impl File for Plain {
    fn read(&mut self, _offset: u64, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write(&mut self, _offset: u64, _data: &[u8]) -> Result<()> {
        Ok(())
    }
    fn truncate(&mut self, _size: u64) -> Result<()> {
        Ok(())
    }
    fn size(&mut self) -> Result<u64> {
        Ok(0)
    }
    fn lock(&mut self, _level: LockLevel) -> Result<()> {
        Ok(())
    }
    fn unlock(&mut self, _level: LockLevel) -> Result<()> {
        Ok(())
    }
    fn check_reserved_lock(&mut self) -> Result<bool> {
        Ok(false)
    }
}

/// A VFS with only the required methods, to run the trait's defaults.
struct PlainVfs;

impl Vfs for PlainVfs {
    type File = Plain;
    fn open(&self, _name: Option<&str>, _flags: OpenFlags) -> Result<Plain> {
        Ok(Plain)
    }
    fn delete(&self, _name: &str) -> Result<()> {
        Ok(())
    }
    fn access(&self, _name: &str, _access: Access) -> Result<bool> {
        Ok(false)
    }
}

fn unique(prefix: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A registered [`MemVfs`] whose callbacks the tests call directly.
struct Raw {
    vfs: *mut ffi::sqlite3_vfs,
    plan: Plan,
    pragmas: Pragmas,
}

/// The memory SQLite would give an open file, aligned for a pointer.
struct Memory(Vec<u64>);

impl Memory {
    fn file(&mut self) -> *mut ffi::sqlite3_file {
        self.0.as_mut_ptr().cast()
    }
}

impl Raw {
    fn new() -> Self {
        let name = unique("raw");
        let vfs = MemVfs::default();
        let plan = vfs.plan.clone();
        let pragmas = Arc::clone(&vfs.pragmas);
        register(&name, vfs).unwrap();
        let name = CString::new(name).unwrap();
        // SAFETY: a valid C string; the VFS was just registered.
        let vfs = unsafe { ffi::sqlite3_vfs_find(name.as_ptr()) };
        assert!(!vfs.is_null());
        Self { vfs, plan, pragmas }
    }

    fn base(&self) -> &ffi::sqlite3_vfs {
        // SAFETY: a registered VFS, never freed.
        unsafe { &*self.vfs }
    }

    /// Opens `name` with the VFS. Returns the code and the file's memory.
    fn open(&self, name: Option<&CStr>, out: Option<&mut c_int>) -> (c_int, Memory) {
        let size = usize::try_from(self.base().szOsFile).unwrap();
        let mut memory = Memory(vec![0; size.div_ceil(8)]);
        let out = out.map_or(ptr::null_mut(), ptr::from_mut);
        let name = name.map_or(ptr::null(), CStr::as_ptr);
        let open = self.base().xOpen.unwrap();
        // SAFETY: the arguments are valid as SQLite would give them.
        let rc = unsafe { open(self.vfs, name, memory.file(), ffi::SQLITE_OPEN_MAIN_DB, out) };
        (rc, memory)
    }

    /// Opens a file that must succeed.
    fn opened(&self) -> Memory {
        let (rc, memory) = self.open(Some(c"file"), None);
        assert_eq!(rc, ffi::SQLITE_OK);
        memory
    }
}

/// The method table of an open file.
fn methods(memory: &mut Memory) -> &'static ffi::sqlite3_io_methods {
    // SAFETY: the open set `pMethods` to the VFS's table, never freed.
    unsafe { &*(*memory.file()).pMethods }
}

#[test]
fn sql_runs_through_the_vfs() {
    let name = unique("sql");
    register(&name, MemVfs::default()).unwrap();
    assert!(exists(&name));
    let flags = SqlFlags::SQLITE_OPEN_READ_WRITE | SqlFlags::SQLITE_OPEN_CREATE;
    let conn = Connection::open_with_flags_and_vfs("db", flags, name.as_str()).unwrap();
    conn.execute_batch(
        "PRAGMA cache_size = 5;
         CREATE TABLE t(x, pad);
         BEGIN;
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 500)
         INSERT INTO t SELECT i, zeroblob(300) FROM c;
         COMMIT;
         CREATE TEMP TABLE tmp AS SELECT x FROM t;
         DELETE FROM t WHERE x > 10;
         VACUUM;",
    )
    .unwrap();
    let n: i64 = conn
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 10);
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    // A second connection sees the same file.
    let other = Connection::open_with_flags_and_vfs("db", flags, name.as_str()).unwrap();
    let n: i64 = other
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 10);
    // SQLite's functions that use the default VFS work.
    let (random, now): (i64, String) = conn
        .query_row("SELECT random(), datetime('now')", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(random != 0 || now.starts_with("20"));
}

#[test]
fn pragmas_reach_the_file() {
    let name = unique("pragma");
    let vfs = MemVfs::default();
    let pragmas = Arc::clone(&vfs.pragmas);
    register(&name, vfs).unwrap();
    let flags = SqlFlags::SQLITE_OPEN_READ_WRITE | SqlFlags::SQLITE_OPEN_CREATE;
    let conn = Connection::open_with_flags_and_vfs("db", flags, name.as_str()).unwrap();
    conn.execute_batch("PRAGMA mem_hello; PRAGMA mem_set = 7; PRAGMA user_version = 3;")
        .unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 3);
    assert_eq!(
        *pragmas.lock().unwrap(),
        [
            ("mem_hello".to_owned(), None),
            ("mem_set".to_owned(), Some("7".to_owned()))
        ]
    );
}

#[test]
fn errors_and_panics_reach_sql_as_codes() {
    let name = unique("errors");
    let vfs = MemVfs::default();
    let plan = vfs.plan.clone();
    register(&name, vfs).unwrap();
    let flags = SqlFlags::SQLITE_OPEN_READ_WRITE | SqlFlags::SQLITE_OPEN_CREATE;
    plan.set("open", Action::Panic);
    let err = Connection::open_with_flags_and_vfs("db", flags, name.as_str())
        .and_then(|c| c.execute_batch("CREATE TABLE t(x)"))
        .unwrap_err();
    assert_eq!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::CannotOpen)
    );
    let conn = Connection::open_with_flags_and_vfs("db", flags, name.as_str()).unwrap();
    conn.execute_batch("CREATE TABLE t(x)").unwrap();
    plan.set("write", Action::Panic);
    let err = conn.execute("INSERT INTO t VALUES (1)", []).unwrap_err();
    assert_eq!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::SystemIoFailure)
    );
    // The connection still works after the panic.
    conn.execute("INSERT INTO t VALUES (2)", []).unwrap();
}

#[test]
fn register_checks_the_name() {
    assert_eq!(register("a\0b", MemVfs::default()), Err(ffi::SQLITE_MISUSE));
    assert!(!exists("a\0b"));
    assert!(!exists("no such vfs"));
}

#[test]
fn open_paths() {
    let raw = Raw::new();
    let mut out = 0;
    let (rc, _memory) = raw.open(Some(c"f"), Some(&mut out));
    assert_eq!((rc, out), (ffi::SQLITE_OK, ffi::SQLITE_OPEN_MAIN_DB));
    let (rc, _memory) = raw.open(None, None);
    assert_eq!(rc, ffi::SQLITE_OK);
    for (action, code) in [
        (Action::Fail(ffi::SQLITE_PERM), ffi::SQLITE_PERM),
        (Action::Panic, ffi::SQLITE_CANTOPEN),
    ] {
        raw.plan.set("open", action);
        let (rc, mut memory) = raw.open(Some(c"f"), None);
        assert_eq!(rc, code);
        // SAFETY: the open wrote the slot, so `pMethods` can be read.
        assert!(unsafe { (*memory.file()).pMethods }.is_null());
    }
    let (rc, _memory) = raw.open(Some(c"\xff"), None);
    assert_eq!(rc, ffi::SQLITE_CANTOPEN);
    assert!(OpenFlags(ffi::SQLITE_OPEN_MAIN_DB).is_main_db());
    assert!(!OpenFlags(ffi::SQLITE_OPEN_TEMP_DB).is_main_db());
}

#[test]
fn vfs_methods() {
    let raw = Raw::new();
    let base = raw.base();
    let (delete, access, full) = (
        base.xDelete.unwrap(),
        base.xAccess.unwrap(),
        base.xFullPathname.unwrap(),
    );
    let _memory = raw.opened();
    let mut found = 7;
    // SAFETY: valid arguments, as SQLite would give them, in this block.
    unsafe {
        for flag in [
            ffi::SQLITE_ACCESS_EXISTS,
            ffi::SQLITE_ACCESS_READ,
            ffi::SQLITE_ACCESS_READWRITE,
        ] {
            assert_eq!(access(raw.vfs, c"file".as_ptr(), flag, &raw mut found), 0);
            assert_eq!(found, 1);
        }
        assert_eq!(
            access(raw.vfs, c"file".as_ptr(), 99, &raw mut found),
            ffi::SQLITE_IOERR_ACCESS
        );
        assert_eq!(
            access(raw.vfs, ptr::null(), 0, &raw mut found),
            ffi::SQLITE_IOERR_ACCESS
        );
        raw.plan.set("access", Action::Panic);
        assert_eq!(
            access(raw.vfs, c"file".as_ptr(), 0, &raw mut found),
            ffi::SQLITE_IOERR_ACCESS
        );

        assert_eq!(delete(raw.vfs, c"file".as_ptr(), 0), 0);
        assert_eq!(access(raw.vfs, c"file".as_ptr(), 0, &raw mut found), 0);
        assert_eq!(found, 0);
        assert_eq!(delete(raw.vfs, ptr::null(), 0), ffi::SQLITE_IOERR_DELETE);
        raw.plan.set("delete", Action::Fail(ffi::SQLITE_IOERR));
        assert_eq!(delete(raw.vfs, c"x".as_ptr(), 0), ffi::SQLITE_IOERR);

        let mut out = [1 as c_char; 8];
        assert_eq!(full(raw.vfs, c"abc".as_ptr(), 8, out.as_mut_ptr()), 0);
        assert_eq!(CStr::from_ptr(out.as_ptr()), c"abc");
        // "abcdefgh" and its zero byte do not fit in 8 bytes.
        assert_eq!(
            full(raw.vfs, c"abcdefgh".as_ptr(), 8, out.as_mut_ptr()),
            ffi::SQLITE_CANTOPEN
        );
        assert_eq!(
            full(raw.vfs, c"abc".as_ptr(), -1, out.as_mut_ptr()),
            ffi::SQLITE_CANTOPEN
        );
        assert_eq!(
            full(raw.vfs, c"zero".as_ptr(), 8, out.as_mut_ptr()),
            ffi::SQLITE_CANTOPEN
        );
        assert_eq!(
            full(raw.vfs, ptr::null(), 8, out.as_mut_ptr()),
            ffi::SQLITE_CANTOPEN
        );
    }
    // The default `full_pathname` returns the name itself.
    assert_eq!(PlainVfs.full_pathname("x"), Ok("x".to_owned()));
    assert_eq!(PlainVfs.delete("x"), Ok(()));
    assert_eq!(PlainVfs.access("x", Access::Exists), Ok(false));
}

#[test]
fn read_write_size_truncate() {
    let raw = Raw::new();
    let mut memory = raw.opened();
    let m = methods(&mut memory);
    let file = memory.file();
    let (read, write, truncate, size, sync) = (
        m.xRead.unwrap(),
        m.xWrite.unwrap(),
        m.xTruncate.unwrap(),
        m.xFileSize.unwrap(),
        m.xSync.unwrap(),
    );
    let mut buf = [9_u8; 8];
    let mut len = 0;
    // SAFETY: valid arguments, as SQLite would give them, in this block.
    unsafe {
        assert_eq!(write(file, b"abcd".as_ptr().cast(), 4, 0), 0);
        assert_eq!(
            write(file, b"ab".as_ptr().cast(), -1, 0),
            ffi::SQLITE_IOERR_WRITE
        );
        assert_eq!(
            write(file, b"ab".as_ptr().cast(), 2, -1),
            ffi::SQLITE_IOERR_WRITE
        );
        assert_eq!(size(file, &raw mut len), 0);
        assert_eq!(len, 4);
        // A short read fills the rest with zeros.
        assert_eq!(
            read(file, buf.as_mut_ptr().cast(), 8, 0),
            ffi::SQLITE_IOERR_SHORT_READ
        );
        assert_eq!(&buf, b"abcd\0\0\0\0");
        assert_eq!(read(file, buf.as_mut_ptr().cast(), 2, 1), 0);
        assert_eq!(&buf[..2], b"bc");
        assert_eq!(
            read(file, buf.as_mut_ptr().cast(), -1, 0),
            ffi::SQLITE_IOERR_READ
        );
        assert_eq!(
            read(file, buf.as_mut_ptr().cast(), 1, -1),
            ffi::SQLITE_IOERR_READ
        );
        raw.plan.set("read", Action::Panic);
        assert_eq!(
            read(file, buf.as_mut_ptr().cast(), 1, 0),
            ffi::SQLITE_IOERR_READ
        );
        raw.plan.set("read", Action::Fail(ffi::SQLITE_IOERR_NOMEM));
        assert_eq!(
            read(file, buf.as_mut_ptr().cast(), 1, 0),
            ffi::SQLITE_IOERR_NOMEM
        );

        assert_eq!(truncate(file, 2), 0);
        assert_eq!(truncate(file, -1), ffi::SQLITE_IOERR_TRUNCATE);
        assert_eq!(size(file, &raw mut len), 0);
        assert_eq!(len, 2);
        raw.plan.set("size", Action::Huge);
        assert_eq!(size(file, &raw mut len), ffi::SQLITE_IOERR_FSTAT);
        raw.plan.set("size", Action::Fail(ffi::SQLITE_IOERR));
        assert_eq!(size(file, &raw mut len), ffi::SQLITE_IOERR);
        assert_eq!(sync(file, 0), 0);
    }
    let close = m.xClose.unwrap();
    // SAFETY: the file is open; it is not used after the close.
    assert_eq!(unsafe { close(file) }, 0);
}

#[test]
fn locks_and_controls() {
    let raw = Raw::new();
    let mut memory = raw.opened();
    let m = methods(&mut memory);
    let file = memory.file();
    let (lock, unlock, reserved, control) = (
        m.xLock.unwrap(),
        m.xUnlock.unwrap(),
        m.xCheckReservedLock.unwrap(),
        m.xFileControl.unwrap(),
    );
    let mut out = 0;
    // SAFETY: valid arguments, as SQLite would give them, in this block.
    unsafe {
        for level in 0..=4 {
            assert_eq!(lock(file, level), 0);
        }
        assert_eq!(lock(file, 5), ffi::SQLITE_IOERR_LOCK);
        raw.plan.set("lock", Action::Fail(ffi::SQLITE_BUSY));
        assert_eq!(lock(file, 1), ffi::SQLITE_BUSY);
        assert_eq!(unlock(file, 0), 0);
        assert_eq!(unlock(file, -1), ffi::SQLITE_IOERR_UNLOCK);
        assert_eq!(reserved(file, &raw mut out), 0);
        assert_eq!(out, 1);
        raw.plan.set("check_reserved_lock", Action::Panic);
        assert_eq!(
            reserved(file, &raw mut out),
            ffi::SQLITE_IOERR_CHECKRESERVEDLOCK
        );

        for op in [
            ffi::SQLITE_FCNTL_BEGIN_ATOMIC_WRITE,
            ffi::SQLITE_FCNTL_COMMIT_ATOMIC_WRITE,
            ffi::SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE,
        ] {
            assert_eq!(control(file, op, ptr::null_mut()), 0);
        }
        assert_eq!(
            control(file, ffi::SQLITE_FCNTL_VFSNAME, ptr::null_mut()),
            ffi::SQLITE_NOTFOUND
        );
        let mut args: [*const c_char; 3] = [ptr::null(), c"mem_x".as_ptr(), c"1".as_ptr()];
        assert_eq!(
            control(file, ffi::SQLITE_FCNTL_PRAGMA, args.as_mut_ptr().cast()),
            0
        );
        args[2] = ptr::null();
        assert_eq!(
            control(file, ffi::SQLITE_FCNTL_PRAGMA, args.as_mut_ptr().cast()),
            0
        );
        args[1] = c"\xff".as_ptr();
        assert_eq!(
            control(file, ffi::SQLITE_FCNTL_PRAGMA, args.as_mut_ptr().cast()),
            ffi::SQLITE_NOTFOUND
        );
        args[1] = c"mem_x".as_ptr();
        args[2] = c"\xff".as_ptr();
        assert_eq!(
            control(file, ffi::SQLITE_FCNTL_PRAGMA, args.as_mut_ptr().cast()),
            ffi::SQLITE_NOTFOUND
        );
        raw.plan.set("file_control", Action::Panic);
        assert_eq!(
            control(file, ffi::SQLITE_FCNTL_VFSNAME, ptr::null_mut()),
            ffi::SQLITE_IOERR
        );
    }
    assert_eq!(
        *raw.pragmas.lock().unwrap(),
        [
            ("mem_x".to_owned(), Some("1".to_owned())),
            ("mem_x".to_owned(), None)
        ]
    );
    let (sector, device) = (m.xSectorSize.unwrap(), m.xDeviceCharacteristics.unwrap());
    // SAFETY: as above.
    unsafe {
        assert_eq!(sector(file), 512);
        assert_eq!(device(file), ffi::SQLITE_IOCAP_ATOMIC);
        raw.plan.set("sector_size", Action::Panic);
        assert_eq!(sector(file), DEFAULT_SECTOR_SIZE);
        raw.plan.set("device_characteristics", Action::Panic);
        assert_eq!(device(file), 0);
    }
    let close = m.xClose.unwrap();
    raw.plan.set("close", Action::Panic);
    // SAFETY: the file is open; it is not used after the close.
    assert_eq!(unsafe { close(file) }, ffi::SQLITE_IOERR_CLOSE);
    let mut second = raw.opened();
    raw.plan.set("close", Action::Fail(ffi::SQLITE_IOERR));
    // SAFETY: as above.
    assert_eq!(unsafe { close(second.file()) }, ffi::SQLITE_IOERR);
}

#[test]
fn trait_defaults() {
    let mut file = Plain;
    assert_eq!(file.sync(), Ok(()));
    assert_eq!(file.close(), Ok(()));
    assert_eq!(file.sector_size(), DEFAULT_SECTOR_SIZE);
    assert_eq!(file.device_characteristics(), 0);
    assert_eq!(
        file.file_control(FileControl::BeginAtomicWrite),
        Err(ffi::SQLITE_NOTFOUND)
    );
    assert_eq!(file.read(0, &mut []), Ok(0));
    assert_eq!(file.write(0, &[]), Ok(()));
    assert_eq!(file.truncate(0), Ok(()));
    assert_eq!(file.size(), Ok(0));
    assert_eq!(file.lock(LockLevel::Shared), Ok(()));
    assert_eq!(file.unlock(LockLevel::None), Ok(()));
    assert_eq!(file.check_reserved_lock(), Ok(false));
    assert!(PlainVfs.open(None, OpenFlags(0)).is_ok());
    assert!(LockLevel::None < LockLevel::Shared && LockLevel::Pending < LockLevel::Exclusive);
}

#[test]
fn the_default_vfs_does_the_rest() {
    let raw = Raw::new();
    let base = raw.base();
    let mut bytes = [0 as c_char; 64];
    let mut now = 0.0;
    let mut now_ms = 0;
    // SAFETY: valid arguments, as SQLite would give them, in this block.
    unsafe {
        assert_eq!(
            base.xRandomness.unwrap()(raw.vfs, 16, bytes.as_mut_ptr()),
            16
        );
        assert_eq!(base.xSleep.unwrap()(raw.vfs, 0), 0);
        assert_eq!(base.xCurrentTime.unwrap()(raw.vfs, &raw mut now), 0);
        assert!(now > 2_400_000.0, "a Julian day number");
        assert_eq!(base.xCurrentTimeInt64.unwrap()(raw.vfs, &raw mut now_ms), 0);
        assert!(now_ms > 0);
        base.xGetLastError.unwrap()(raw.vfs, 64, bytes.as_mut_ptr());
        let library = base.xDlOpen.unwrap()(raw.vfs, c"no-such-library-for-pando".as_ptr());
        assert!(library.is_null());
        base.xDlError.unwrap()(raw.vfs, 64, bytes.as_mut_ptr());
    }
    // On Unix a null name opens the program itself, so a libc symbol can be
    // found through it.
    #[cfg(unix)]
    // SAFETY: as above.
    unsafe {
        let library = base.xDlOpen.unwrap()(raw.vfs, ptr::null());
        assert!(!library.is_null());
        let symbol = base.xDlSym.unwrap()(raw.vfs, library, c"malloc".as_ptr());
        assert!(symbol.is_some());
        base.xDlClose.unwrap()(raw.vfs, library);
    }
}

#[test]
fn a_default_vfs_without_methods() {
    // A VFS whose default VFS has none of the delegated methods.
    // SAFETY: an all-zero `sqlite3_vfs` is valid: null pointers and `None`.
    let mut empty: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
    empty.iVersion = 1;
    // SAFETY: as above.
    let mut vfs: ffi::sqlite3_vfs = unsafe { std::mem::zeroed() };
    vfs.pAppData = (&raw mut empty).cast();
    let vfs = &raw mut vfs;
    let mut bytes = [0 as c_char; 8];
    let (mut now, mut now_ms) = (0.0, 0);
    // SAFETY: the delegates only read `pAppData`, which is valid.
    unsafe {
        assert!(x_dl_open(vfs, ptr::null()).is_null());
        x_dl_error(vfs, 8, bytes.as_mut_ptr());
        assert!(x_dl_sym(vfs, ptr::null_mut(), c"x".as_ptr()).is_none());
        x_dl_close(vfs, ptr::null_mut());
        assert_eq!(x_randomness(vfs, 8, bytes.as_mut_ptr()), 0);
        assert_eq!(x_sleep(vfs, 0), 0);
        assert_eq!(x_current_time(vfs, &raw mut now), ffi::SQLITE_ERROR);
        assert_eq!(
            x_current_time_int64(vfs, &raw mut now_ms),
            ffi::SQLITE_ERROR
        );
        assert_eq!(x_get_last_error(vfs, 8, bytes.as_mut_ptr()), 0);
    }
}
