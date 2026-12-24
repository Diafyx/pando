//! The SQLite VFS glue of pando: [`register`] makes a [`Vfs`] available to
//! SQLite, and every SQLite callback becomes a call on the [`Vfs`] or
//! [`File`] trait. Both traits are safe, so a VFS needs no unsafe code.
//!
//! - Errors are SQLite result codes (`SQLITE_IOERR`, `SQLITE_BUSY`, ...).
//!   The constants are in `libsqlite3_sys`, also re-exported as
//!   `rusqlite::ffi`.
//! - A panic in a trait method never unwinds into SQLite: the callback
//!   catches it and returns an error code (`SQLITE_IOERR_READ` for a read,
//!   and so on).
//! - Randomness, sleep, the current time and loading extensions go to the
//!   default VFS.
//! - Files use version 1 of `sqlite3_io_methods`: no shared memory (so no
//!   WAL mode) and no memory-mapped reads.
//!
//! This crate holds all of pando's unsafe code, so that pando-db can keep
//! `unsafe_code = "forbid"`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::slice;

use libsqlite3_sys as ffi;

/// The result of a VFS call. The error is a SQLite result code.
pub type Result<T> = std::result::Result<T, i32>;

/// The longest path SQLite asks [`Vfs::full_pathname`] for, in bytes.
const MAX_PATH: c_int = 512;

/// The value of [`File::sector_size`] unless a file says otherwise. It is
/// also SQLite's own default.
pub const DEFAULT_SECTOR_SIZE: i32 = 4096;

/// A file lock level. SQLite moves a file up and down these in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockLevel {
    /// No lock.
    None,
    /// Reading.
    Shared,
    /// About to write. At most one file holds it.
    Reserved,
    /// Waiting for readers to leave before writing.
    Pending,
    /// Writing.
    Exclusive,
}

impl LockLevel {
    fn from_c(level: c_int) -> Option<Self> {
        match level {
            ffi::SQLITE_LOCK_NONE => Some(Self::None),
            ffi::SQLITE_LOCK_SHARED => Some(Self::Shared),
            ffi::SQLITE_LOCK_RESERVED => Some(Self::Reserved),
            ffi::SQLITE_LOCK_PENDING => Some(Self::Pending),
            ffi::SQLITE_LOCK_EXCLUSIVE => Some(Self::Exclusive),
            _ => None,
        }
    }
}

/// The `SQLITE_OPEN_*` flags of a [`Vfs::open`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFlags(pub i32);

impl OpenFlags {
    /// Whether the file is a main database file, rather than a journal or
    /// temp file.
    #[must_use]
    pub fn is_main_db(self) -> bool {
        self.0 & ffi::SQLITE_OPEN_MAIN_DB != 0
    }
}

/// What a [`Vfs::access`] call asks about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Whether it exists.
    Exists,
    /// Whether it can be read and written.
    ReadWrite,
    /// Whether it can be read.
    Read,
}

/// A file control that SQLite sends to [`File::file_control`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileControl<'a> {
    /// `SQLITE_FCNTL_BEGIN_ATOMIC_WRITE`: the writes up to the next commit or
    /// rollback form one batch.
    BeginAtomicWrite,
    /// `SQLITE_FCNTL_COMMIT_ATOMIC_WRITE`: write the batch, all or nothing.
    CommitAtomicWrite,
    /// `SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE`: drop the batch.
    RollbackAtomicWrite,
    /// `SQLITE_FCNTL_PRAGMA`: a `PRAGMA name = arg` that SQLite asks the VFS
    /// about first. `Ok` means the VFS handled it (the pragma returns no
    /// rows); `SQLITE_NOTFOUND` lets SQLite handle it.
    Pragma {
        /// The pragma name.
        name: &'a str,
        /// The argument, if any.
        arg: Option<&'a str>,
    },
    /// Any other file control, by its `SQLITE_FCNTL_*` number. Its argument
    /// is not passed on, so only `Ok` or an error code can answer it.
    Other(i32),
}

/// A VFS: SQLite opens its files through it.
///
/// SQLite calls it from any thread, also at the same time.
pub trait Vfs: Send + Sync + 'static {
    /// An open file.
    type File: File;

    /// Opens a file. `name` is `None` for a temp file that has no name.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_CANTOPEN`.
    fn open(&self, name: Option<&str>, flags: OpenFlags) -> Result<Self::File>;

    /// Deletes a file.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_DELETE`.
    fn delete(&self, name: &str) -> Result<()>;

    /// Answers whether a file exists, or can be read or written.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_ACCESS`.
    fn access(&self, name: &str, access: Access) -> Result<bool>;

    /// The full name of a file. By default the name itself.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_CANTOPEN`. A name longer than
    /// 511 bytes also gives `SQLITE_CANTOPEN`.
    fn full_pathname(&self, name: &str) -> Result<String> {
        Ok(name.to_owned())
    }
}

/// An open file. SQLite makes one call at a time on a file, but may move it
/// between threads.
pub trait File: Send + 'static {
    /// Reads from `offset` into `buf` and returns how many bytes it read.
    /// Fewer than `buf.len()` means the file ended: the rest of `buf` is then
    /// filled with zeros for SQLite.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_READ`.
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize>;

    /// Writes all of `data` at `offset`.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_WRITE`.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<()>;

    /// Sets the file size to `size` bytes.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_TRUNCATE`.
    fn truncate(&mut self, size: u64) -> Result<()>;

    /// Makes the file durable. By default it does nothing.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_FSYNC`.
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }

    /// The file size in bytes.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_FSTAT`.
    fn size(&mut self) -> Result<u64>;

    /// Raises the lock to `level`.
    ///
    /// # Errors
    ///
    /// `SQLITE_BUSY` if another file holds a lock in the way, or another
    /// SQLite result code.
    fn lock(&mut self, level: LockLevel) -> Result<()>;

    /// Lowers the lock to `level`, which is [`LockLevel::Shared`] or
    /// [`LockLevel::None`].
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_UNLOCK`.
    fn unlock(&mut self, level: LockLevel) -> Result<()>;

    /// Whether any file holds a [`LockLevel::Reserved`] lock or higher on
    /// this file.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_CHECKRESERVEDLOCK`.
    fn check_reserved_lock(&mut self) -> Result<bool>;

    /// Handles a file control. By default none: `SQLITE_NOTFOUND`.
    ///
    /// # Errors
    ///
    /// `SQLITE_NOTFOUND` for a control the file does not handle, or another
    /// SQLite result code if it failed.
    fn file_control(&mut self, control: FileControl<'_>) -> Result<()> {
        let _ = control;
        Err(ffi::SQLITE_NOTFOUND)
    }

    /// The sector size in bytes. By default [`DEFAULT_SECTOR_SIZE`].
    fn sector_size(&mut self) -> i32 {
        DEFAULT_SECTOR_SIZE
    }

    /// The `SQLITE_IOCAP_*` flags of the file. By default none.
    fn device_characteristics(&mut self) -> i32 {
        0
    }

    /// Closes the file. It is dropped right after, also on error.
    ///
    /// # Errors
    ///
    /// A SQLite result code, usually `SQLITE_IOERR_CLOSE`.
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Whether a VFS named `name` is registered with SQLite.
#[must_use]
pub fn exists(name: &str) -> bool {
    let Ok(name) = CString::new(name) else {
        return false;
    };
    // SAFETY: `name` is a valid C string for the call; the result is only
    // compared with null.
    !unsafe { ffi::sqlite3_vfs_find(name.as_ptr()) }.is_null()
}

/// Registers `vfs` with SQLite under `name`. It is not made the default VFS.
///
/// The VFS stays registered until the process ends: SQLite may use it until
/// then, so its memory is never freed. Registering a name that is taken adds
/// a second VFS that SQLite does not find; check with [`exists`] first.
///
/// # Errors
///
/// `SQLITE_MISUSE` if `name` holds a zero byte. Otherwise the code from
/// `sqlite3_vfs_register`, which fails only if SQLite cannot initialize; the
/// memory is then leaked too.
pub fn register<V: Vfs>(name: &str, vfs: V) -> Result<()> {
    let name = CString::new(name).map_err(|_| ffi::SQLITE_MISUSE)?;
    // SAFETY: a null name asks for the default VFS. A VFS stays registered,
    // and so valid, until it is unregistered; pando never unregisters one.
    let default = NonNull::new(unsafe { ffi::sqlite3_vfs_find(ptr::null()) });
    let default = default.ok_or(ffi::SQLITE_ERROR)?;
    let slot_size = c_int::try_from(size_of::<Slot<V::File>>()).map_err(|_| ffi::SQLITE_ERROR)?;
    let registered = Box::into_raw(Box::new(Registered {
        base: ffi::sqlite3_vfs {
            iVersion: 2,
            szOsFile: slot_size,
            mxPathname: MAX_PATH,
            pNext: ptr::null_mut(),
            zName: name.into_raw(),
            pAppData: default.as_ptr().cast(),
            xOpen: Some(x_open::<V>),
            xDelete: Some(x_delete::<V>),
            xAccess: Some(x_access::<V>),
            xFullPathname: Some(x_full_pathname::<V>),
            xDlOpen: Some(x_dl_open),
            xDlError: Some(x_dl_error),
            xDlSym: Some(x_dl_sym),
            xDlClose: Some(x_dl_close),
            xRandomness: Some(x_randomness),
            xSleep: Some(x_sleep),
            xCurrentTime: Some(x_current_time),
            xGetLastError: Some(x_get_last_error),
            xCurrentTimeInt64: Some(x_current_time_int64),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        },
        methods: io_methods::<V::File>(),
        vfs,
    }));
    // SAFETY: `registered` points to a live `Registered` whose first field
    // is a complete `sqlite3_vfs`, and it is never freed.
    let rc = unsafe { ffi::sqlite3_vfs_register(registered.cast(), 0) };
    (rc == ffi::SQLITE_OK).then_some(()).ok_or(rc)
}

/// What [`register`] gives SQLite. `base` must be the first field: SQLite
/// passes a pointer to it back to the callbacks, which cast it to the whole
/// struct. `base.pAppData` is the default VFS.
#[repr(C)]
struct Registered<V: Vfs> {
    base: ffi::sqlite3_vfs,
    /// The method table of every file this VFS opens.
    methods: ffi::sqlite3_io_methods,
    vfs: V,
}

/// The memory SQLite gives a file, `szOsFile` bytes. `base` must be the first
/// field, as for [`Registered`]. `file` is null until the open succeeds.
#[repr(C)]
struct Slot<F> {
    base: ffi::sqlite3_file,
    file: *mut F,
}

fn io_methods<F: File>() -> ffi::sqlite3_io_methods {
    ffi::sqlite3_io_methods {
        iVersion: 1,
        xClose: Some(x_close::<F>),
        xRead: Some(x_read::<F>),
        xWrite: Some(x_write::<F>),
        xTruncate: Some(x_truncate::<F>),
        xSync: Some(x_sync::<F>),
        xFileSize: Some(x_file_size::<F>),
        xLock: Some(x_lock::<F>),
        xUnlock: Some(x_unlock::<F>),
        xCheckReservedLock: Some(x_check_reserved_lock::<F>),
        xFileControl: Some(x_file_control::<F>),
        xSectorSize: Some(x_sector_size::<F>),
        xDeviceCharacteristics: Some(x_device_characteristics::<F>),
        xShmMap: None,
        xShmLock: None,
        xShmBarrier: None,
        xShmUnmap: None,
        xFetch: None,
        xUnfetch: None,
    }
}

/// Runs `f`, and turns its result into a SQLite result code. A panic becomes
/// `fail`.
fn guard(fail: c_int, f: impl FnOnce() -> Result<()>) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => ffi::SQLITE_OK,
        Ok(Err(code)) => code,
        Err(_) => fail,
    }
}

/// The [`Registered`] struct of a VFS that [`register`] made.
///
/// # Safety
///
/// `vfs` must be a pointer that SQLite passed to a callback of a VFS
/// registered by [`register::<V>`].
unsafe fn registered<'a, V: Vfs>(vfs: *mut ffi::sqlite3_vfs) -> &'a Registered<V> {
    // SAFETY: by the caller, `vfs` is the first field of a `Registered<V>`
    // that is never freed. SQLite never changes it.
    unsafe { &*vfs.cast::<Registered<V>>() }
}

/// The Rust file of an open SQLite file.
///
/// # Safety
///
/// `file` must be a pointer that SQLite passed to a method of the table
/// from [`io_methods::<F>`], which SQLite only does after a successful open.
/// SQLite makes one call at a time on a file, so the `&mut` is unique.
unsafe fn file<'a, F>(file: *mut ffi::sqlite3_file) -> &'a mut F {
    // SAFETY: by the caller, `file` is the first field of a `Slot<F>` whose
    // `file` was set by a successful `x_open` and is freed only in `x_close`.
    unsafe { &mut *(*file.cast::<Slot<F>>()).file }
}

/// A C string from SQLite as UTF-8, or `fail`.
///
/// # Safety
///
/// `name` must be null or a valid C string that lives for `'a`.
unsafe fn text<'a>(name: *const c_char, fail: c_int) -> Result<&'a str> {
    if name.is_null() {
        return Err(fail);
    }
    // SAFETY: not null (checked above) and valid by the caller.
    unsafe { CStr::from_ptr(name) }.to_str().map_err(|_| fail)
}

unsafe extern "C" fn x_open<V: Vfs>(
    vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let slot = file.cast::<Slot<V::File>>();
    // SAFETY: SQLite gives `szOsFile` bytes at `file`, which is the size of
    // a `Slot`, aligned for a pointer. A null `pMethods` tells SQLite not to
    // call `xClose` if the open fails.
    unsafe {
        slot.write(Slot {
            base: ffi::sqlite3_file {
                pMethods: ptr::null(),
            },
            file: ptr::null_mut(),
        });
    }
    // SAFETY: SQLite calls `x_open` only on the VFS that `register::<V>` made.
    let registered = unsafe { registered::<V>(vfs) };
    guard(ffi::SQLITE_CANTOPEN, || {
        let name = if name.is_null() {
            None
        } else {
            // SAFETY: SQLite passes a valid C string that lives while the
            // file is open; it is only used during this call.
            Some(unsafe { text(name, ffi::SQLITE_CANTOPEN) }?)
        };
        let opened = registered.vfs.open(name, OpenFlags(flags))?;
        if !out_flags.is_null() {
            // SAFETY: not null, and SQLite points it at a writable int.
            unsafe { *out_flags = flags };
        }
        // SAFETY: `slot` was initialized above. The table lives as long as
        // `registered`, which is never freed.
        unsafe {
            (*slot).file = Box::into_raw(Box::new(opened));
            (*slot).base.pMethods = &raw const registered.methods;
        }
        Ok(())
    })
}

unsafe extern "C" fn x_delete<V: Vfs>(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    // SAFETY: SQLite calls this only on the VFS that `register::<V>` made.
    let registered = unsafe { registered::<V>(vfs) };
    guard(ffi::SQLITE_IOERR_DELETE, || {
        // SAFETY: SQLite passes a C string valid for the call.
        registered
            .vfs
            .delete(unsafe { text(name, ffi::SQLITE_IOERR_DELETE) }?)
    })
}

unsafe extern "C" fn x_access<V: Vfs>(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    // SAFETY: SQLite calls this only on the VFS that `register::<V>` made.
    let registered = unsafe { registered::<V>(vfs) };
    guard(ffi::SQLITE_IOERR_ACCESS, || {
        let access = match flags {
            ffi::SQLITE_ACCESS_EXISTS => Access::Exists,
            ffi::SQLITE_ACCESS_READWRITE => Access::ReadWrite,
            ffi::SQLITE_ACCESS_READ => Access::Read,
            _ => return Err(ffi::SQLITE_IOERR_ACCESS),
        };
        // SAFETY: SQLite passes a C string valid for the call.
        let name = unsafe { text(name, ffi::SQLITE_IOERR_ACCESS) }?;
        let found = registered.vfs.access(name, access)?;
        // SAFETY: SQLite points `out` at a writable int.
        unsafe { *out = c_int::from(found) };
        Ok(())
    })
}

unsafe extern "C" fn x_full_pathname<V: Vfs>(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    size: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: SQLite calls this only on the VFS that `register::<V>` made.
    let registered = unsafe { registered::<V>(vfs) };
    guard(ffi::SQLITE_CANTOPEN, || {
        // SAFETY: SQLite passes a C string valid for the call.
        let full = registered
            .vfs
            .full_pathname(unsafe { text(name, ffi::SQLITE_CANTOPEN) }?)?;
        let size = usize::try_from(size).map_err(|_| ffi::SQLITE_CANTOPEN)?;
        let full = CString::new(full).map_err(|_| ffi::SQLITE_CANTOPEN)?;
        let bytes = full.as_bytes_with_nul();
        if bytes.len() > size {
            return Err(ffi::SQLITE_CANTOPEN);
        }
        // SAFETY: SQLite gives `size` writable bytes at `out`, and `bytes`
        // is no longer.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr().cast(), out, bytes.len()) };
        Ok(())
    })
}

/// The default VFS, which [`register`] keeps in `pAppData`.
///
/// # Safety
///
/// `vfs` must be a VFS made by [`register`].
unsafe fn default_vfs(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    // SAFETY: by the caller, `vfs` is valid; `register` set `pAppData` to a
    // registered VFS.
    unsafe { (*vfs).pAppData.cast() }
}

unsafe extern "C" fn x_dl_open(vfs: *mut ffi::sqlite3_vfs, name: *const c_char) -> *mut c_void {
    // SAFETY: `vfs` was made by `register`; the default VFS gets SQLite's own
    // arguments with itself as the VFS.
    unsafe {
        let default = default_vfs(vfs);
        match (*default).xDlOpen {
            Some(f) => f(default, name),
            None => ptr::null_mut(),
        }
    }
}

unsafe extern "C" fn x_dl_error(vfs: *mut ffi::sqlite3_vfs, size: c_int, out: *mut c_char) {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        if let Some(f) = (*default).xDlError {
            f(default, size, out);
        }
    }
}

/// A symbol from a loaded library, as `xDlSym` returns it.
type Symbol = Option<unsafe extern "C" fn(*mut ffi::sqlite3_vfs, *mut c_void, *const c_char)>;

unsafe extern "C" fn x_dl_sym(
    vfs: *mut ffi::sqlite3_vfs,
    library: *mut c_void,
    name: *const c_char,
) -> Symbol {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        (*default).xDlSym.and_then(|f| f(default, library, name))
    }
}

unsafe extern "C" fn x_dl_close(vfs: *mut ffi::sqlite3_vfs, library: *mut c_void) {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        if let Some(f) = (*default).xDlClose {
            f(default, library);
        }
    }
}

unsafe extern "C" fn x_randomness(
    vfs: *mut ffi::sqlite3_vfs,
    size: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        (*default).xRandomness.map_or(0, |f| f(default, size, out))
    }
}

unsafe extern "C" fn x_sleep(vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        (*default).xSleep.map_or(0, |f| f(default, micros))
    }
}

unsafe extern "C" fn x_current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        (*default)
            .xCurrentTime
            .map_or(ffi::SQLITE_ERROR, |f| f(default, out))
    }
}

unsafe extern "C" fn x_current_time_int64(
    vfs: *mut ffi::sqlite3_vfs,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: as in `x_dl_open`. The field exists only from version 2 on.
    unsafe {
        let default = default_vfs(vfs);
        match (*default).xCurrentTimeInt64 {
            Some(f) if (*default).iVersion >= 2 => f(default, out),
            _ => ffi::SQLITE_ERROR,
        }
    }
}

unsafe extern "C" fn x_get_last_error(
    vfs: *mut ffi::sqlite3_vfs,
    size: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: as in `x_dl_open`.
    unsafe {
        let default = default_vfs(vfs);
        (*default)
            .xGetLastError
            .map_or(0, |f| f(default, size, out))
    }
}

unsafe extern "C" fn x_close<F: File>(file: *mut ffi::sqlite3_file) -> c_int {
    let slot = file.cast::<Slot<F>>();
    guard(ffi::SQLITE_IOERR_CLOSE, || {
        // SAFETY: SQLite calls `xClose` once, after a successful open, and
        // never uses the file again. So the box is taken back exactly once.
        let mut owned = unsafe { Box::from_raw((*slot).file) };
        // SAFETY: as above; the slot no longer owns the file.
        unsafe { (*slot).file = ptr::null_mut() };
        owned.close()
    })
}

unsafe extern "C" fn x_read<F: File>(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    guard(ffi::SQLITE_IOERR_READ, || {
        let amount = usize::try_from(amount).map_err(|_| ffi::SQLITE_IOERR_READ)?;
        let offset = u64::try_from(offset).map_err(|_| ffi::SQLITE_IOERR_READ)?;
        // SAFETY: SQLite gives `amount` writable bytes at `buf`.
        let buf = unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), amount) };
        // SAFETY: called through the table of an open file.
        let n = unsafe { self::file::<F>(file) }.read(offset, buf)?;
        match buf.get_mut(n..) {
            Some(rest) if !rest.is_empty() => {
                rest.fill(0);
                Err(ffi::SQLITE_IOERR_SHORT_READ)
            }
            _ => Ok(()),
        }
    })
}

unsafe extern "C" fn x_write<F: File>(
    file: *mut ffi::sqlite3_file,
    data: *const c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    guard(ffi::SQLITE_IOERR_WRITE, || {
        let amount = usize::try_from(amount).map_err(|_| ffi::SQLITE_IOERR_WRITE)?;
        let offset = u64::try_from(offset).map_err(|_| ffi::SQLITE_IOERR_WRITE)?;
        // SAFETY: SQLite gives `amount` readable bytes at `data`.
        let data = unsafe { slice::from_raw_parts(data.cast::<u8>(), amount) };
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.write(offset, data)
    })
}

unsafe extern "C" fn x_truncate<F: File>(
    file: *mut ffi::sqlite3_file,
    size: ffi::sqlite3_int64,
) -> c_int {
    guard(ffi::SQLITE_IOERR_TRUNCATE, || {
        let size = u64::try_from(size).map_err(|_| ffi::SQLITE_IOERR_TRUNCATE)?;
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.truncate(size)
    })
}

unsafe extern "C" fn x_sync<F: File>(file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_FSYNC, || {
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.sync()
    })
}

unsafe extern "C" fn x_file_size<F: File>(
    file: *mut ffi::sqlite3_file,
    out: *mut ffi::sqlite3_int64,
) -> c_int {
    guard(ffi::SQLITE_IOERR_FSTAT, || {
        // SAFETY: called through the table of an open file.
        let size = unsafe { self::file::<F>(file) }.size()?;
        let size = i64::try_from(size).map_err(|_| ffi::SQLITE_IOERR_FSTAT)?;
        // SAFETY: SQLite points `out` at a writable int64.
        unsafe { *out = size };
        Ok(())
    })
}

unsafe extern "C" fn x_lock<F: File>(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_LOCK, || {
        let level = LockLevel::from_c(level).ok_or(ffi::SQLITE_IOERR_LOCK)?;
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.lock(level)
    })
}

unsafe extern "C" fn x_unlock<F: File>(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_UNLOCK, || {
        let level = LockLevel::from_c(level).ok_or(ffi::SQLITE_IOERR_UNLOCK)?;
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.unlock(level)
    })
}

unsafe extern "C" fn x_check_reserved_lock<F: File>(
    file: *mut ffi::sqlite3_file,
    out: *mut c_int,
) -> c_int {
    guard(ffi::SQLITE_IOERR_CHECKRESERVEDLOCK, || {
        // SAFETY: called through the table of an open file.
        let reserved = unsafe { self::file::<F>(file) }.check_reserved_lock()?;
        // SAFETY: SQLite points `out` at a writable int.
        unsafe { *out = c_int::from(reserved) };
        Ok(())
    })
}

unsafe extern "C" fn x_file_control<F: File>(
    file: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    guard(ffi::SQLITE_IOERR, || {
        let control = match op {
            ffi::SQLITE_FCNTL_BEGIN_ATOMIC_WRITE => FileControl::BeginAtomicWrite,
            ffi::SQLITE_FCNTL_COMMIT_ATOMIC_WRITE => FileControl::CommitAtomicWrite,
            ffi::SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE => FileControl::RollbackAtomicWrite,
            ffi::SQLITE_FCNTL_PRAGMA => {
                // SAFETY: for this op SQLite passes an array of three C
                // strings: the result (left null here), the name and the
                // argument (null for none). They live for the call.
                let (name, arg) = unsafe {
                    let args = arg.cast::<*const c_char>();
                    (*args.add(1), *args.add(2))
                };
                // SAFETY: as above.
                let name = unsafe { text(name, ffi::SQLITE_NOTFOUND) }?;
                // SAFETY: as above.
                let arg = (!arg.is_null())
                    .then(|| unsafe { text(arg, ffi::SQLITE_NOTFOUND) })
                    .transpose()?;
                FileControl::Pragma { name, arg }
            }
            other => FileControl::Other(other),
        };
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.file_control(control)
    })
}

unsafe extern "C" fn x_sector_size<F: File>(file: *mut ffi::sqlite3_file) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.sector_size()
    }))
    .unwrap_or(DEFAULT_SECTOR_SIZE)
}

unsafe extern "C" fn x_device_characteristics<F: File>(file: *mut ffi::sqlite3_file) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: called through the table of an open file.
        unsafe { self::file::<F>(file) }.device_characteristics()
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests;
