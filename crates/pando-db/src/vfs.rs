//! A SQLite VFS that keeps each branch of a [`PageStore`] as one database
//! file, so unmodified SQLite runs on top of the page store.
//!
//! - A branch is opened by its name: [`BranchVfs::open`].
//! - Page `n` of the main database file is page `n` of the branch. The page
//!   size is fixed at [`PAGE_SIZE`]; other writes fail.
//! - Journal and temp files live in memory, one buffer per open file. They are
//!   never shared, and the VFS reports that they do not exist, so SQLite never
//!   finds a hot journal: a commit here is atomic, so there is nothing to
//!   roll back after a failure.
//! - When SQLite takes the SHARED lock (the start of a read transaction), the
//!   file pins the branch's current state: a fork of the branch, shared by
//!   every reader of that state. All reads in the transaction see it, so a
//!   reader never waits for a writer and never sees half a commit. The pin is
//!   dropped at unlock.
//! - One writer per branch: the RESERVED lock fails with `SQLITE_BUSY` while
//!   another file holds it. It fails with `SQLITE_BUSY_SNAPSHOT` if the file's
//!   pinned state is no longer the branch's latest, because its reads would be
//!   out of date. PENDING and EXCLUSIVE never wait for readers.
//! - Writes go to a buffer private to the file, and reach the branch in one
//!   step at commit. [`CommitMethod`] picks when that happens.
//! - SQLite keeps its page cache and its parsed schema between transactions.
//!   At the start of each read transaction it drops the cache only if bytes
//!   24..40 of the file (the change counter, the page count and the free
//!   list) differ from what it saw last, and it reloads the schema only if
//!   the schema cookie (bytes 40..44) differs. Both values normally only go
//!   up, but a reset can send them back. So each branch keeps a view epoch:
//!   the highest change counter and schema cookie its connections may have
//!   seen. [`BranchVfs::reset`] and every commit make page 1 carry values
//!   above it when needed, so a connection never mistakes a new state for one
//!   it has cached.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pando_vfs_ffi::{Access, File, FileControl, LockLevel, OpenFlags, Vfs};
use rusqlite::ffi as vars;
use rusqlite::{Connection, OpenFlags as ConnectionFlags};

use crate::pagemap::{BranchId, PAGE_SIZE, Page, PageNo, PageStore, SnapshotId};

/// The result of a VFS call; the error is a SQLite result code.
type VfsResult<T> = pando_vfs_ffi::Result<T>;

/// [`PAGE_SIZE`] as SQLite takes it in a pragma.
const PAGE_SIZE_SQL: u16 = 4096;
const _: () = assert!(PAGE_SIZE_SQL as usize == PAGE_SIZE);

/// Where the database header (the start of page 1) keeps the file change
/// counter. SQLite adds one at each commit.
const CHANGE_COUNTER: usize = 24;
/// Where the header keeps the schema cookie. SQLite adds one at each schema
/// change.
const SCHEMA_COOKIE: usize = 40;
/// Where the header keeps the change counter of the commit that last wrote
/// the header's page count. SQLite trusts that page count only while this
/// equals the change counter.
const VERSION_VALID_FOR: usize = 92;

/// What every file reports. The store is in memory, so a write is atomic,
/// never changes other bytes, and happens in order.
const DEVICE_CHARACTERISTICS: i32 = vars::SQLITE_IOCAP_ATOMIC
    | vars::SQLITE_IOCAP_POWERSAFE_OVERWRITE
    | vars::SQLITE_IOCAP_SAFE_APPEND
    | vars::SQLITE_IOCAP_SEQUENTIAL;

/// When a write transaction reaches the branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitMethod {
    /// When SQLite drops its write lock. Connections use
    /// `journal_mode=MEMORY`. A rolled back transaction may write the old
    /// pages back first; pages equal to the branch's are not written again.
    AtUnlock,
    /// At `SQLITE_FCNTL_COMMIT_ATOMIC_WRITE`: the VFS reports
    /// `SQLITE_IOCAP_BATCH_ATOMIC`, so SQLite skips its journal and brackets
    /// the writes of a commit with the batch atomic write file controls.
    ///
    /// SQLite does not use a batch for every commit: not for the first one
    /// on an empty database, not when the journal was spilled to its file
    /// (a transaction larger than the page cache), and not with
    /// `synchronous=OFF`. Those commits happen at unlock, as with
    /// [`CommitMethod::AtUnlock`].
    BatchAtomic,
}

/// Why a [`BranchVfs`] call failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// SQLite refused to register the VFS. Holds the SQLite error code.
    Register(i32),
    /// A VFS with this name is registered already.
    NameTaken(String),
    /// No branch has this name.
    UnknownBranch(String),
    /// A branch with this name exists already.
    BranchExists(String),
    /// The branch has an open write transaction, so it cannot be reset.
    WriteInProgress(String),
    /// The page store failed.
    Store(crate::pagemap::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Register(code) => write!(f, "SQLite could not register the VFS (code {code})"),
            Self::NameTaken(name) => write!(f, "a VFS named {name:?} is registered already"),
            Self::UnknownBranch(name) => write!(f, "no branch is named {name:?}"),
            Self::BranchExists(name) => write!(f, "a branch named {name:?} exists already"),
            Self::WriteInProgress(name) => write!(
                f,
                "branch {name:?} has an open write transaction; commit or roll it back first"
            ),
            Self::Store(e) => write!(f, "page store error: {e:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<crate::pagemap::Error> for Error {
    fn from(e: crate::pagemap::Error) -> Self {
        Self::Store(e)
    }
}

/// How many commits took each path, to check which method SQLite used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Commits at `SQLITE_FCNTL_COMMIT_ATOMIC_WRITE`.
    pub batch_commits: u64,
    /// Batches SQLite rolled back with `SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE`.
    pub batch_rollbacks: u64,
    /// Commits when a write lock was dropped.
    pub unlock_commits: u64,
}

/// A page store served to SQLite as a VFS. Cloning gives another handle to
/// the same VFS.
pub struct BranchVfs<S> {
    shared: Arc<Shared<S>>,
    name: String,
}

impl<S> Clone for BranchVfs<S> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            name: self.name.clone(),
        }
    }
}

impl<S: PageStore + Send + 'static> BranchVfs<S> {
    /// Registers the VFS with SQLite under `name`, serving the branches of
    /// `store`. The VFS stays registered until the process ends.
    ///
    /// # Errors
    ///
    /// [`Error::NameTaken`] if `name` is registered already,
    /// [`Error::Register`] if `name` holds a zero byte or SQLite fails.
    pub fn register(name: &str, store: S, method: CommitMethod) -> Result<Self, Error> {
        if pando_vfs_ffi::exists(name) {
            return Err(Error::NameTaken(name.to_owned()));
        }
        let shared = Arc::new(Shared {
            method,
            state: Mutex::new(State {
                store,
                branches: HashMap::new(),
                next_file: 0,
                stats: Stats::default(),
            }),
        });
        pando_vfs_ffi::register(name, Adapter(Arc::clone(&shared))).map_err(Error::Register)?;
        Ok(Self {
            shared,
            name: name.to_owned(),
        })
    }

    /// The name the VFS is registered under.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The commit method this VFS was registered with.
    #[must_use]
    pub fn method(&self) -> CommitMethod {
        self.shared.method
    }

    /// Creates an empty branch.
    ///
    /// # Errors
    ///
    /// [`Error::BranchExists`] if the name is taken.
    pub fn create_branch(&self, name: &str) -> Result<(), Error> {
        let mut state = self.shared.lock();
        if state.branches.contains_key(name) {
            return Err(Error::BranchExists(name.to_owned()));
        }
        let id = state.store.create_branch();
        state.branches.insert(name.to_owned(), Branch::new(id));
        Ok(())
    }

    /// Creates the branch `to` with the committed state of `from`. Writes not
    /// yet committed are not included.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`] or [`Error::BranchExists`].
    pub fn fork(&self, from: &str, to: &str) -> Result<(), Error> {
        let mut state = self.shared.lock();
        if state.branches.contains_key(to) {
            return Err(Error::BranchExists(to.to_owned()));
        }
        let source = state
            .branches
            .get(from)
            .ok_or_else(|| Error::UnknownBranch(from.to_owned()))?;
        let (from_id, epoch) = (source.id, source.epoch);
        let id = state.store.fork(from_id)?;
        let mut branch = Branch::new(id);
        // No connection on the new branch has seen anything yet, but the
        // epoch must not be below the page 1 it starts with.
        branch.epoch = epoch;
        state.branches.insert(to.to_owned(), branch);
        Ok(())
    }

    /// Saves the committed state of a branch. Writes not yet committed are
    /// not included.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`].
    pub fn snapshot(&self, branch: &str) -> Result<SnapshotId, Error> {
        let mut state = self.shared.lock();
        let id = state
            .branches
            .get(branch)
            .ok_or_else(|| Error::UnknownBranch(branch.to_owned()))?
            .id;
        Ok(state.store.snapshot(id)?)
    }

    /// Makes the branch equal to a snapshot again. The snapshot may come
    /// from any branch.
    ///
    /// Page 1 of the result gets a change counter and a schema cookie above
    /// the branch's view epoch, written to the store, so every connection
    /// on the branch drops its page cache and its schema at its next read
    /// transaction. Apart from these header fields the branch then equals
    /// the snapshot.
    ///
    /// Open read transactions do not block a reset: each keeps reading the
    /// state it pinned, and sees the reset at its next transaction. It can
    /// no longer write, as after any commit by another connection.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`], [`Error::WriteInProgress`] if a connection
    /// holds a write transaction on the branch, or [`Error::Store`], for
    /// example for an unknown snapshot.
    pub fn reset(&self, branch: &str, to: SnapshotId) -> Result<(), Error> {
        let mut state = self.shared.lock();
        let State {
            store, branches, ..
        } = &mut *state;
        let target = branches
            .get_mut(branch)
            .ok_or_else(|| Error::UnknownBranch(branch.to_owned()))?;
        if target.writer.is_some() {
            return Err(Error::WriteInProgress(branch.to_owned()));
        }
        store.reset(target.id, to)?;
        // New pins must fork the new state, and pinned readers must not
        // write on top of the old one.
        target.version += 1;
        stamp(store, target, true)?;
        Ok(())
    }

    /// The store id of a branch, for calls on the store itself.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownBranch`].
    pub fn branch_id(&self, name: &str) -> Result<BranchId, Error> {
        self.shared
            .lock()
            .branches
            .get(name)
            .map(|b| b.id)
            .ok_or_else(|| Error::UnknownBranch(name.to_owned()))
    }

    /// Runs `f` on the page store, with the VFS locked.
    ///
    /// Change the VFS's branches with [`BranchVfs::reset`], not with
    /// [`PageStore::reset`] here: open connections could keep serving the
    /// old state from their caches.
    pub fn with_store<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        f(&mut self.shared.lock().store)
    }

    /// The commit counters.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.shared.lock().stats
    }

    /// Opens a SQLite connection on the branch `branch`, set up for this
    /// VFS's commit method.
    ///
    /// # Errors
    ///
    /// The SQLite error, for example `SQLITE_CANTOPEN` for an unknown branch.
    pub fn open(&self, branch: &str) -> rusqlite::Result<Connection> {
        let flags = ConnectionFlags::SQLITE_OPEN_READ_WRITE | ConnectionFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags_and_vfs(branch, flags, self.name.as_str())?;
        // Only takes effect on an empty database; 4096 is also SQLite's
        // default. Kept explicit because the VFS refuses any other size.
        conn.pragma_update(None, "page_size", PAGE_SIZE_SQL)?;
        if self.shared.method == CommitMethod::AtUnlock {
            conn.pragma_update(None, "journal_mode", "MEMORY")?;
        }
        Ok(conn)
    }
}

struct Shared<S> {
    method: CommitMethod,
    state: Mutex<State<S>>,
}

impl<S> Shared<S> {
    fn lock(&self) -> MutexGuard<'_, State<S>> {
        // The glue catches a panic in a VFS call and returns an error to
        // SQLite, so the lock can be poisoned. No code path is known to
        // panic. Recover the state rather than fail every later call.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct State<S> {
    store: S,
    branches: HashMap<String, Branch>,
    next_file: u64,
    stats: Stats,
}

/// A branch as the VFS sees it.
struct Branch {
    /// The branch in the store: always the latest committed state.
    id: BranchId,
    /// Counts the commits that changed the branch, and the resets.
    version: u64,
    /// The file that holds the RESERVED lock or higher.
    writer: Option<u64>,
    /// Pinned states by version: a fork of the branch and how many files
    /// pin it. Dropped from the store when the last file unpins it.
    views: HashMap<u64, View>,
    /// The view epoch.
    epoch: Epoch,
    /// A reset left the branch with no pages: the next commit that writes
    /// page 1 must move its values above the epoch, as a reset does.
    restamp: bool,
}

impl Branch {
    fn new(id: BranchId) -> Self {
        Self {
            id,
            version: 0,
            writer: None,
            views: HashMap::new(),
            epoch: Epoch::default(),
            restamp: false,
        }
    }
}

/// A branch's view epoch: the highest change counter and schema cookie that
/// page 1 of the branch has held, so the highest any connection on it may
/// have seen. It only goes up, and while the branch has pages, page 1 of its
/// latest state holds exactly these values.
#[derive(Clone, Copy, Default)]
struct Epoch {
    counter: u32,
    cookie: u32,
}

fn header_field(page: &Page, at: usize) -> u32 {
    u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
}

fn set_header_field(page: &mut Page, at: usize, value: u32) {
    page[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

/// Makes page 1 of the branch's latest state carry a change counter and a
/// schema cookie that no connection on the branch can have cached with
/// other content, and raises the epoch to them.
///
/// After a reset both always move above the epoch: the state may come from
/// another branch or from the past, so equal values prove nothing. If the
/// reset left the branch with no pages, there is no header yet, and the
/// next commit that writes one gets the same treatment, since SQLite starts
/// both values from zero on an empty file.
///
/// After any other commit SQLite has normally done it already (the counter
/// is the epoch plus one; the cookie equals the epoch, or is one more after
/// a schema change). The values are only fixed when they are not, for
/// example when a connection in `locking_mode=EXCLUSIVE` counts only its
/// first commit.
///
/// A fix always moves the counter too, above both the epoch and the value
/// SQLite wrote. The writer has page 1 as it wrote it in its cache, and
/// only a different counter makes it read the fixed page again.
///
/// The version-valid-for field moves with the counter only when it matched
/// it, so SQLite trusts the header's page count exactly when it did before.
/// Counters wrap after 2^32 commits, as in SQLite itself.
fn stamp<S: PageStore>(
    store: &mut S,
    branch: &mut Branch,
    reset: bool,
) -> Result<(), crate::pagemap::Error> {
    let Some(page) = store.get(branch.id, 1)? else {
        branch.restamp |= reset;
        return Ok(());
    };
    let reset = reset || branch.restamp;
    let mut page = *page;
    let counter = header_field(&page, CHANGE_COUNTER);
    let cookie = header_field(&page, SCHEMA_COOKIE);
    let epoch = branch.epoch;
    let new_cookie = reset || cookie < epoch.cookie;
    let new = if new_cookie || counter <= epoch.counter {
        let new = Epoch {
            counter: counter.max(epoch.counter).wrapping_add(1),
            cookie: if new_cookie {
                cookie.max(epoch.cookie).wrapping_add(1)
            } else {
                cookie
            },
        };
        if header_field(&page, VERSION_VALID_FOR) == counter {
            set_header_field(&mut page, VERSION_VALID_FOR, new.counter);
        }
        set_header_field(&mut page, CHANGE_COUNTER, new.counter);
        set_header_field(&mut page, SCHEMA_COOKIE, new.cookie);
        store.put(branch.id, 1, &page)?;
        new
    } else {
        Epoch { counter, cookie }
    };
    branch.epoch = new;
    branch.restamp = false;
    Ok(())
}

struct View {
    id: BranchId,
    users: usize,
}

/// The state a file has pinned.
#[derive(Clone, Copy)]
struct Pin {
    version: u64,
    id: BranchId,
}

/// Writes not yet in the branch, and the file size they give.
#[derive(Default)]
struct Writes {
    pages: BTreeMap<PageNo, Box<Page>>,
    len: Option<PageNo>,
}

/// An open file.
struct Handle<S> {
    shared: Arc<Shared<S>>,
    kind: Kind,
}

enum Kind {
    Main(Box<MainFile>),
    Memory(Vec<u8>),
}

struct MainFile {
    branch: String,
    file: u64,
    lock: LockLevel,
    pin: Option<Pin>,
    pending: Writes,
    /// Writes since `SQLITE_FCNTL_BEGIN_ATOMIC_WRITE`, if one is open.
    batch: Option<Writes>,
}

/// The VFS that [`pando_vfs_ffi`] serves to SQLite.
struct Adapter<S>(Arc<Shared<S>>);

/// Every store error is an IO error to SQLite.
fn io_err(_: crate::pagemap::Error) -> i32 {
    vars::SQLITE_IOERR
}

fn page_of(offset: usize) -> VfsResult<PageNo> {
    PageNo::try_from(offset / PAGE_SIZE + 1).map_err(|_| vars::SQLITE_FULL)
}

fn bytes(pages: PageNo) -> usize {
    // A u32 page count fits in usize on every platform pando supports.
    usize::try_from(pages).unwrap_or(usize::MAX) * PAGE_SIZE
}

/// A file offset or size from SQLite as a `usize`.
fn to_usize(n: u64) -> VfsResult<usize> {
    usize::try_from(n).map_err(|_| vars::SQLITE_FULL)
}

impl<S: PageStore> State<S> {
    fn branch(&mut self, name: &str) -> VfsResult<&mut Branch> {
        self.branches.get_mut(name).ok_or(vars::SQLITE_IOERR)
    }

    /// Pins the branch's latest state.
    fn pin(&mut self, name: &str) -> VfsResult<Pin> {
        let branch = self.branch(name)?;
        let version = branch.version;
        if let Some(view) = branch.views.get_mut(&version) {
            view.users += 1;
            return Ok(Pin {
                version,
                id: view.id,
            });
        }
        let source = branch.id;
        let id = self.store.fork(source).map_err(io_err)?;
        self.branch(name)?
            .views
            .insert(version, View { id, users: 1 });
        Ok(Pin { version, id })
    }

    fn unpin(&mut self, name: &str, pin: Pin) -> VfsResult<()> {
        let branch = self.branch(name)?;
        // Every pin has its view until its last user unpins it.
        let view = branch
            .views
            .get_mut(&pin.version)
            .ok_or(vars::SQLITE_IOERR)?;
        view.users -= 1;
        if view.users == 0 {
            branch.views.remove(&pin.version);
            self.store.drop_branch(pin.id).map_err(io_err)?;
        }
        Ok(())
    }

    /// Writes `layers` to the branch in one step, later layers over earlier
    /// ones. Pages equal to the branch's are skipped; the version moves only
    /// if something changed.
    fn commit(&mut self, name: &str, layers: &[&Writes]) -> VfsResult<bool> {
        let id = self.branch(name)?.id;
        let old_len = self.store.len(id).map_err(io_err)?;
        let new_len = layers.iter().rev().find_map(|w| w.len).unwrap_or(old_len);
        let mut changed = false;
        if new_len < old_len {
            self.store.truncate(id, new_len).map_err(io_err)?;
            changed = true;
        }
        for writes in layers {
            for (&page, data) in writes.pages.range(..=new_len) {
                if self.store.get(id, page).map_err(io_err)? != Some(&**data) {
                    self.store.put(id, page, data).map_err(io_err)?;
                    changed = true;
                }
            }
        }
        // Keep the last page, even if SQLite never wrote it, so the store's
        // length is the file size.
        if new_len > 0 && self.store.get(id, new_len).map_err(io_err)?.is_none() {
            self.store
                .put(id, new_len, &[0; PAGE_SIZE])
                .map_err(io_err)?;
            changed = true;
        }
        if changed {
            let branch = self.branches.get_mut(name).ok_or(vars::SQLITE_IOERR)?;
            stamp(&mut self.store, branch, false).map_err(io_err)?;
            branch.version += 1;
        }
        Ok(changed)
    }
}

impl MainFile {
    /// The buffer new writes go to.
    fn writes(&mut self) -> &mut Writes {
        self.batch.as_mut().unwrap_or(&mut self.pending)
    }

    /// The store branch reads fall through to.
    fn source<S>(&self, state: &State<S>) -> VfsResult<BranchId> {
        match self.pin {
            Some(pin) => Ok(pin.id),
            None => state
                .branches
                .get(&self.branch)
                .map(|b| b.id)
                .ok_or(vars::SQLITE_IOERR),
        }
    }

    /// The file size in pages.
    fn len<S: PageStore>(&self, state: &State<S>) -> VfsResult<PageNo> {
        let buffered = self.batch.as_ref().and_then(|b| b.len);
        match buffered.or(self.pending.len) {
            Some(len) => Ok(len),
            None => state.store.len(self.source(state)?).map_err(io_err),
        }
    }

    /// Copies page `page` into `out`.
    fn read_page<S: PageStore>(
        &self,
        state: &State<S>,
        page: PageNo,
        out: &mut Page,
    ) -> VfsResult<()> {
        let buffered = self
            .batch
            .as_ref()
            .and_then(|b| b.pages.get(&page))
            .or_else(|| self.pending.pages.get(&page));
        if let Some(data) = buffered {
            out.copy_from_slice(&data[..]);
            return Ok(());
        }
        match state.store.get(self.source(state)?, page).map_err(io_err)? {
            Some(data) => out.copy_from_slice(data),
            None => out.fill(0),
        }
        Ok(())
    }

    /// Commits the pending writes, if any, and moves the pin to the result.
    /// The writes are dropped even if the commit fails: the transaction is
    /// over either way.
    fn commit<S: PageStore>(&mut self, state: &mut State<S>) -> VfsResult<()> {
        let writes = std::mem::take(&mut self.pending);
        if writes.pages.is_empty() && writes.len.is_none() {
            return Ok(());
        }
        if state.commit(&self.branch, &[&writes])? {
            state.stats.unlock_commits += 1;
        }
        self.repin(state)
    }

    /// Commits the pending writes and the batch. On failure both are kept:
    /// SQLite then rolls the batch back and retries with a journal.
    fn commit_batch<S: PageStore>(&mut self, state: &mut State<S>) -> VfsResult<()> {
        let batch = self.batch.as_ref().ok_or(vars::SQLITE_NOTFOUND)?;
        if state.commit(&self.branch, &[&self.pending, batch])? {
            state.stats.batch_commits += 1;
        }
        self.pending = Writes::default();
        self.batch = None;
        self.repin(state)
    }

    /// Moves the pin to the branch's latest state, if the file holds one.
    fn repin<S: PageStore>(&mut self, state: &mut State<S>) -> VfsResult<()> {
        if let Some(old) = self.pin.take() {
            self.pin = Some(state.pin(&self.branch)?);
            state.unpin(&self.branch, old)?;
        }
        Ok(())
    }

    /// Drops the write lock and the pin, as on close.
    fn release<S: PageStore>(&mut self, state: &mut State<S>) -> VfsResult<()> {
        let branch = state.branch(&self.branch)?;
        if branch.writer == Some(self.file) {
            branch.writer = None;
        }
        if let Some(pin) = self.pin.take() {
            state.unpin(&self.branch, pin)?;
        }
        Ok(())
    }
}

impl<S: PageStore + Send + 'static> Vfs for Adapter<S> {
    type File = Handle<S>;

    fn open(&self, path: Option<&str>, flags: OpenFlags) -> VfsResult<Handle<S>> {
        let shared = Arc::clone(&self.0);
        if !flags.is_main_db() {
            let kind = Kind::Memory(Vec::new());
            return Ok(Handle { shared, kind });
        }
        let name = path.ok_or(vars::SQLITE_CANTOPEN)?;
        let mut state = self.0.lock();
        if !state.branches.contains_key(name) {
            return Err(vars::SQLITE_CANTOPEN);
        }
        state.next_file += 1;
        let kind = Kind::Main(Box::new(MainFile {
            branch: name.to_owned(),
            file: state.next_file,
            lock: LockLevel::None,
            pin: None,
            pending: Writes::default(),
            batch: None,
        }));
        drop(state);
        Ok(Handle { shared, kind })
    }

    fn delete(&self, _path: &str) -> VfsResult<()> {
        // Only journals are deleted, and each lives in its open file.
        Ok(())
    }

    fn access(&self, path: &str, _access: Access) -> VfsResult<bool> {
        Ok(self.0.lock().branches.contains_key(path))
    }
}

impl<S: PageStore + Send + 'static> File for Handle<S> {
    fn size(&mut self) -> VfsResult<u64> {
        let size = match &self.kind {
            Kind::Memory(data) => data.len(),
            Kind::Main(file) => bytes(file.len(&self.shared.lock())?),
        };
        u64::try_from(size).map_err(|_| vars::SQLITE_FULL)
    }

    fn truncate(&mut self, size: u64) -> VfsResult<()> {
        let size = to_usize(size)?;
        match &mut self.kind {
            Kind::Memory(data) => data.truncate(size),
            Kind::Main(file) => {
                if !size.is_multiple_of(PAGE_SIZE) {
                    return Err(vars::SQLITE_IOERR_TRUNCATE);
                }
                let pages = PageNo::try_from(size / PAGE_SIZE).map_err(|_| vars::SQLITE_FULL)?;
                let writes = file.writes();
                writes.pages.retain(|&page, _| page <= pages);
                writes.len = Some(pages);
            }
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> VfsResult<()> {
        let offset = to_usize(offset)?;
        match &mut self.kind {
            Kind::Memory(buf) => {
                let end = offset + data.len();
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[offset..end].copy_from_slice(data);
            }
            Kind::Main(file) => {
                let page: &Page = data.try_into().map_err(|_| vars::SQLITE_IOERR_WRITE)?;
                if !offset.is_multiple_of(PAGE_SIZE) {
                    return Err(vars::SQLITE_IOERR_WRITE);
                }
                let number = page_of(offset)?;
                let len = file.len(&self.shared.lock())?;
                let writes = file.writes();
                writes.pages.insert(number, Box::new(*page));
                writes.len = Some(len.max(number));
            }
        }
        Ok(())
    }

    fn read(&mut self, offset: u64, data: &mut [u8]) -> VfsResult<usize> {
        let offset = to_usize(offset)?;
        match &self.kind {
            Kind::Memory(buf) => {
                let available = buf.get(offset..).unwrap_or_default();
                let n = available.len().min(data.len());
                data[..n].copy_from_slice(&available[..n]);
                Ok(n)
            }
            Kind::Main(file) => {
                let state = self.shared.lock();
                let end = bytes(file.len(&state)?);
                let mut page = [0; PAGE_SIZE];
                let mut done = 0;
                while done < data.len() && offset + done < end {
                    let at = offset + done;
                    file.read_page(&state, page_of(at)?, &mut page)?;
                    let start = at % PAGE_SIZE;
                    let n = (PAGE_SIZE - start).min(data.len() - done);
                    data[done..done + n].copy_from_slice(&page[start..start + n]);
                    done += n;
                }
                Ok(done)
            }
        }
    }

    fn lock(&mut self, level: LockLevel) -> VfsResult<()> {
        let Kind::Main(file) = &mut self.kind else {
            return Ok(());
        };
        let mut state = self.shared.lock();
        if level >= LockLevel::Shared && file.pin.is_none() {
            file.pin = Some(state.pin(&file.branch)?);
        }
        if level >= LockLevel::Reserved && file.lock < LockLevel::Reserved {
            let me = file.file;
            let pinned = file.pin.map(|p| p.version);
            let branch = state.branch(&file.branch)?;
            if branch.writer.is_some_and(|w| w != me) {
                return Err(vars::SQLITE_BUSY);
            }
            if pinned != Some(branch.version) {
                return Err(vars::SQLITE_BUSY_SNAPSHOT);
            }
            branch.writer = Some(me);
        }
        file.lock = file.lock.max(level);
        Ok(())
    }

    fn unlock(&mut self, level: LockLevel) -> VfsResult<()> {
        let Kind::Main(file) = &mut self.kind else {
            return Ok(());
        };
        let mut state = self.shared.lock();
        if level < LockLevel::Reserved && file.lock >= LockLevel::Reserved {
            // SQLite always closes a batch before it unlocks. If one were
            // left open, its writes were never committed: drop them.
            file.batch = None;
            let result = file.commit(&mut state);
            // The file holds RESERVED or higher, so it is the writer.
            state.branch(&file.branch)?.writer = None;
            result?;
        }
        if level == LockLevel::None
            && let Some(pin) = file.pin.take()
        {
            state.unpin(&file.branch, pin)?;
        }
        file.lock = level;
        Ok(())
    }

    fn check_reserved_lock(&mut self) -> VfsResult<bool> {
        match &self.kind {
            Kind::Memory(_) => Ok(false),
            Kind::Main(file) => Ok(self.shared.lock().branch(&file.branch)?.writer.is_some()),
        }
    }

    fn close(&mut self) -> VfsResult<()> {
        match &mut self.kind {
            Kind::Memory(_) => Ok(()),
            Kind::Main(file) => file.release(&mut self.shared.lock()),
        }
    }

    fn device_characteristics(&mut self) -> i32 {
        match self.shared.method {
            CommitMethod::AtUnlock => DEVICE_CHARACTERISTICS,
            CommitMethod::BatchAtomic => DEVICE_CHARACTERISTICS | vars::SQLITE_IOCAP_BATCH_ATOMIC,
        }
    }

    fn file_control(&mut self, control: FileControl<'_>) -> VfsResult<()> {
        let Kind::Main(file) = &mut self.kind else {
            return Err(vars::SQLITE_NOTFOUND);
        };
        match control {
            FileControl::BeginAtomicWrite if self.shared.method == CommitMethod::BatchAtomic => {
                file.batch = Some(Writes::default());
            }
            FileControl::CommitAtomicWrite => file.commit_batch(&mut self.shared.lock())?,
            FileControl::RollbackAtomicWrite if file.batch.is_some() => {
                file.batch = None;
                self.shared.lock().stats.batch_rollbacks += 1;
            }
            _ => return Err(vars::SQLITE_NOTFOUND),
        }
        Ok(())
    }
}

/// Paths SQLite does not take on its own, called through the VFS traits.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::pagemap::RadixMap;

    const MAIN: OpenFlags = OpenFlags(vars::SQLITE_OPEN_MAIN_DB);
    const JOURNAL: OpenFlags = OpenFlags(vars::SQLITE_OPEN_MAIN_JOURNAL);
    const PAGE: u64 = PAGE_SIZE as u64;

    /// A VFS that is not registered, with one empty branch, `main`.
    fn adapter(method: CommitMethod) -> Adapter<RadixMap> {
        let mut store = RadixMap::new();
        let mut branches = HashMap::new();
        branches.insert("main".to_owned(), Branch::new(store.create_branch()));
        Adapter(Arc::new(Shared {
            method,
            state: Mutex::new(State {
                store,
                branches,
                next_file: 0,
                stats: Stats::default(),
            }),
        }))
    }

    #[test]
    fn memory_files() {
        let vfs = adapter(CommitMethod::AtUnlock);
        let mut file = vfs.open(None, JOURNAL).unwrap();
        file.write(2, b"abc").unwrap();
        assert_eq!(file.size(), Ok(5));
        file.write(3, b"B").unwrap();
        let mut buf = [9; 8];
        assert_eq!(file.read(1, &mut buf), Ok(4));
        assert_eq!(&buf[..4], b"\0aBc");
        assert_eq!(file.read(10, &mut buf), Ok(0));
        file.truncate(1).unwrap();
        assert_eq!(file.size(), Ok(1));
        file.lock(LockLevel::Exclusive).unwrap();
        file.unlock(LockLevel::None).unwrap();
        assert_eq!(file.check_reserved_lock(), Ok(false));
        assert_eq!(
            file.file_control(FileControl::BeginAtomicWrite),
            Err(vars::SQLITE_NOTFOUND)
        );
        assert_eq!(file.device_characteristics(), DEVICE_CHARACTERISTICS);
        file.close().unwrap();
        assert_eq!(vfs.delete("main-journal"), Ok(()));
        assert_eq!(vfs.access("main", Access::Exists), Ok(true));
        assert_eq!(vfs.access("main-journal", Access::Exists), Ok(false));
    }

    #[test]
    fn main_file_rules() {
        let vfs = adapter(CommitMethod::BatchAtomic);
        assert_eq!(vfs.open(None, MAIN).err(), Some(vars::SQLITE_CANTOPEN));
        assert_eq!(
            vfs.open(Some("nope"), MAIN).err(),
            Some(vars::SQLITE_CANTOPEN)
        );
        let mut file = vfs.open(Some("main"), MAIN).unwrap();
        // Only whole, aligned pages.
        assert_eq!(file.write(0, &[0; 100]), Err(vars::SQLITE_IOERR_WRITE));
        assert_eq!(
            file.write(1, &[0; PAGE_SIZE]),
            Err(vars::SQLITE_IOERR_WRITE)
        );
        assert_eq!(file.truncate(100), Err(vars::SQLITE_IOERR_TRUNCATE));
        assert_eq!(
            file.device_characteristics(),
            DEVICE_CHARACTERISTICS | vars::SQLITE_IOCAP_BATCH_ATOMIC
        );
        for control in [
            FileControl::Other(vars::SQLITE_FCNTL_SIZE_HINT),
            FileControl::Pragma {
                name: "page_size",
                arg: None,
            },
            FileControl::CommitAtomicWrite,
            FileControl::RollbackAtomicWrite,
        ] {
            assert_eq!(file.file_control(control), Err(vars::SQLITE_NOTFOUND));
        }

        // Closing with the write lock and a pin held releases both.
        let mut other = vfs.open(Some("main"), MAIN).unwrap();
        file.lock(LockLevel::Shared).unwrap();
        file.lock(LockLevel::Reserved).unwrap();
        assert_eq!(other.check_reserved_lock(), Ok(true));
        file.close().unwrap();
        assert_eq!(other.check_reserved_lock(), Ok(false));
        other.lock(LockLevel::Reserved).unwrap();
        other.unlock(LockLevel::None).unwrap();
        assert!(vfs.0.lock().branches["main"].views.is_empty());
    }

    #[test]
    fn at_unlock_ignores_batches() {
        let vfs = adapter(CommitMethod::AtUnlock);
        let mut file = vfs.open(Some("main"), MAIN).unwrap();
        assert_eq!(
            file.file_control(FileControl::BeginAtomicWrite),
            Err(vars::SQLITE_NOTFOUND)
        );
        assert_eq!(file.device_characteristics(), DEVICE_CHARACTERISTICS);
    }

    #[test]
    fn batches_without_a_lock() {
        let vfs = adapter(CommitMethod::BatchAtomic);
        let mut file = vfs.open(Some("main"), MAIN).unwrap();
        let mut page = [1; PAGE_SIZE];
        // Two pages that were never written read as zeros.
        file.truncate(2 * PAGE).unwrap();
        assert_eq!(file.size(), Ok(2 * PAGE));
        assert_eq!(file.read(0, &mut page), Ok(PAGE_SIZE));
        assert_eq!(page, [0; PAGE_SIZE]);

        // Reads see the batch; a rollback drops it.
        file.file_control(FileControl::BeginAtomicWrite).unwrap();
        file.write(0, &[7; PAGE_SIZE]).unwrap();
        file.read(0, &mut page).unwrap();
        assert_eq!(page, [7; PAGE_SIZE]);
        file.file_control(FileControl::RollbackAtomicWrite).unwrap();
        file.read(0, &mut page).unwrap();
        assert_eq!(page, [0; PAGE_SIZE]);

        // A commit writes the pending size too: the store keeps page 2.
        file.file_control(FileControl::BeginAtomicWrite).unwrap();
        file.write(0, &[7; PAGE_SIZE]).unwrap();
        file.file_control(FileControl::CommitAtomicWrite).unwrap();
        let id = vfs.0.lock().branches["main"].id;
        assert_eq!(vfs.0.lock().store.len(id), Ok(2));

        // A batch that changes nothing is not counted.
        file.file_control(FileControl::BeginAtomicWrite).unwrap();
        file.write(0, &[7; PAGE_SIZE]).unwrap();
        file.file_control(FileControl::CommitAtomicWrite).unwrap();
        let stats = vfs.0.lock().stats;
        assert_eq!((stats.batch_commits, stats.batch_rollbacks), (1, 1));
    }

    /// SQLite before 3.7.0 did not write version-valid-for, so it can
    /// differ from the change counter. It then stays as it is, and SQLite
    /// goes on using the file size instead of the header's page count.
    #[test]
    fn stamp_keeps_an_old_version_valid_for() {
        let mut store = RadixMap::new();
        let mut branch = Branch::new(store.create_branch());
        let mut page = [0; PAGE_SIZE];
        set_header_field(&mut page, CHANGE_COUNTER, 5);
        set_header_field(&mut page, SCHEMA_COOKIE, 1);
        set_header_field(&mut page, VERSION_VALID_FOR, 3);
        store.put(branch.id, 1, &page).unwrap();
        stamp(&mut store, &mut branch, true).unwrap();
        let page = store.get(branch.id, 1).unwrap().unwrap();
        assert_eq!(header_field(page, CHANGE_COUNTER), 6);
        assert_eq!(header_field(page, SCHEMA_COOKIE), 2);
        assert_eq!(header_field(page, VERSION_VALID_FOR), 3);
        assert_eq!((branch.epoch.counter, branch.epoch.cookie), (6, 2));
    }

    #[test]
    fn errors_display() {
        let store = crate::pagemap::Error::UnknownBranch(BranchId(3));
        let cases = [
            (
                Error::Register(1),
                "SQLite could not register the VFS (code 1)",
            ),
            (
                Error::NameTaken("v".into()),
                "a VFS named \"v\" is registered already",
            ),
            (Error::UnknownBranch("b".into()), "no branch is named \"b\""),
            (
                Error::BranchExists("b".into()),
                "a branch named \"b\" exists already",
            ),
            (
                Error::WriteInProgress("b".into()),
                "branch \"b\" has an open write transaction; commit or roll it back first",
            ),
            (
                Error::from(store),
                "page store error: UnknownBranch(BranchId(3))",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }
}
