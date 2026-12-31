//! An in-memory [`Storage`] for the durable store tests, with exact control
//! of failures and crashes.
//!
//! It follows the rules in `pando::io` the hard way: a write is durable
//! only after a later good sync, a failed sync loses the writes since the
//! last good sync (reads still show them until a crash), and a crash keeps
//! the durable bytes plus, depending on the [`Crash`] mode, none, all or a
//! seeded random part of the writes that were not synced, each possibly
//! torn. Unlike `pando_sim::SimDisk` nothing here is random unless a test
//! asks for it, so a test can name the exact call that fails.

#![allow(dead_code, reason = "each test file uses a different part of it")]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pando::io::{File, Storage, check_name};
use pando::pagemap::{BranchId, PAGE_SIZE, Page, PageNo};
use pando::store::durable::{DurableStore, StoreError};

/// A storage call, to aim a fault at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Open,
    Read,
    Write,
    Sync,
    Len,
    Remove,
}

/// What survives a crash of the writes that were not synced.
#[derive(Clone, Copy, Debug)]
pub enum Crash {
    /// None of them.
    LoseUnsynced,
    /// All of them, in full.
    KeepUnsynced,
    /// Each one with chance 1/2, and a kept one is torn (only a prefix
    /// lands) with chance 1/4. The seed picks.
    Random(u64),
}

/// What happens when an armed fault fires.
#[derive(Clone, Copy, Debug)]
pub enum Effect {
    /// The call fails. A failed write lands the first half of its bytes; a
    /// failed sync loses the writes since the last good sync.
    Fail,
    /// The disk crashes, then the call fails.
    Crash(Crash),
}

#[derive(Debug)]
struct Fault {
    call: Option<Call>,
    /// Matching calls to let through before the one that fires.
    skip: u64,
    effect: Effect,
}

#[derive(Debug, Default)]
struct FileState {
    current: Vec<u8>,
    durable: Vec<u8>,
    /// Writes since the last sync, in order.
    pending: Vec<(u64, Vec<u8>)>,
}

#[derive(Debug, Default)]
struct State {
    files: BTreeMap<String, FileState>,
    faults: Vec<Fault>,
    calls: u64,
    writes: u64,
    syncs: u64,
    reads: u64,
}

/// The disk. Clones share the files.
#[derive(Clone, Debug, Default)]
pub struct MemDisk {
    state: Arc<Mutex<State>>,
}

/// An open file of a [`MemDisk`].
#[derive(Debug)]
pub struct MemFile {
    disk: MemDisk,
    name: String,
}

/// Counters of the calls made, from [`MemDisk::counts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub calls: u64,
    pub writes: u64,
    pub syncs: u64,
    pub reads: u64,
}

fn put(bytes: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let start = usize::try_from(offset).unwrap();
    let end = start + data.len();
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[start..end].copy_from_slice(data);
}

/// splitmix64, for the random crash mode.
fn mix(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl State {
    fn crash(&mut self, mode: Crash) {
        let mut seed = match mode {
            Crash::Random(seed) => seed,
            _ => 0,
        };
        for file in self.files.values_mut() {
            for (offset, mut data) in std::mem::take(&mut file.pending) {
                let keep = match mode {
                    Crash::LoseUnsynced => false,
                    Crash::KeepUnsynced => true,
                    Crash::Random(_) => {
                        if mix(&mut seed).is_multiple_of(4) {
                            let len = mix(&mut seed) % (data.len() as u64 + 1);
                            data.truncate(usize::try_from(len).unwrap());
                        }
                        mix(&mut seed).is_multiple_of(2)
                    }
                };
                if keep {
                    put(&mut file.durable, offset, &data);
                }
            }
            file.current.clone_from(&file.durable);
        }
    }

    /// Counts a call and fires the armed fault if it is due. Returns the
    /// effect when it fires.
    fn begin(&mut self, call: Call) -> Option<Effect> {
        self.calls += 1;
        match call {
            Call::Write => self.writes += 1,
            Call::Sync => self.syncs += 1,
            Call::Read => self.reads += 1,
            _ => {}
        }
        let mut fired = None;
        for (i, fault) in self.faults.iter_mut().enumerate() {
            if fault.call.is_some_and(|c| c != call) {
                continue;
            }
            if fault.skip > 0 {
                fault.skip -= 1;
            } else if fired.is_none() {
                fired = Some(i);
            }
        }
        let effect = self.faults.remove(fired?).effect;
        if let Effect::Crash(mode) = effect {
            self.crash(mode);
        }
        Some(effect)
    }

    fn file(&mut self, name: &str) -> io::Result<&mut FileState> {
        self.files
            .get_mut(name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no file {name:?}")))
    }
}

fn injected() -> io::Error {
    io::Error::other("injected fault")
}

impl MemDisk {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Arms a fault: the call `skip + 1` calls from now (counting only
    /// calls of kind `call`, or every call if `None`) has `effect`. Several
    /// faults can be armed; each fires once.
    pub fn arm(&self, call: Option<Call>, skip: u64, effect: Effect) {
        self.state().faults.push(Fault { call, skip, effect });
    }

    /// Removes the armed faults that have not fired. Returns whether there
    /// were any.
    pub fn disarm(&self) -> bool {
        !std::mem::take(&mut self.state().faults).is_empty()
    }

    pub fn crash(&self, mode: Crash) {
        self.state().crash(mode);
    }

    pub fn counts(&self) -> Counts {
        let state = self.state();
        Counts {
            calls: state.calls,
            writes: state.writes,
            syncs: state.syncs,
            reads: state.reads,
        }
    }

    /// The bytes reads see.
    pub fn bytes(&self, name: &str) -> Vec<u8> {
        self.state().files[name].current.clone()
    }

    /// Changes bytes on the "platter", as bit rot would: in the durable
    /// bytes and in what reads see.
    pub fn poke(&self, name: &str, offset: u64, data: &[u8]) {
        let mut state = self.state();
        let file = state.files.get_mut(name).unwrap();
        put(&mut file.current, offset, data);
        put(&mut file.durable, offset, data);
    }

    /// Flips every bit of one byte.
    pub fn flip(&self, name: &str, offset: u64) {
        let byte = self.bytes(name)[usize::try_from(offset).unwrap()];
        self.poke(name, offset, &[!byte]);
    }

    /// Cuts or grows the file at once, durable.
    pub fn set_file_len(&self, name: &str, len: u64) {
        let mut state = self.state();
        let file = state.files.get_mut(name).unwrap();
        let len = usize::try_from(len).unwrap();
        file.current.resize(len, 0);
        file.durable.resize(len, 0);
        file.pending.clear();
    }
}

impl Storage for MemDisk {
    type File = MemFile;

    fn open(&self, name: &str, create: bool) -> io::Result<MemFile> {
        check_name(name)?;
        let mut state = self.state();
        if state.begin(Call::Open).is_some() {
            return Err(injected());
        }
        if create {
            state.files.entry(name.to_owned()).or_default();
        } else {
            state.file(name)?;
        }
        Ok(MemFile {
            disk: self.clone(),
            name: name.to_owned(),
        })
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        check_name(name)?;
        let mut state = self.state();
        if state.begin(Call::Remove).is_some() {
            return Err(injected());
        }
        state.file(name)?;
        state.files.remove(name);
        Ok(())
    }
}

impl File for MemFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let mut state = self.disk.state();
        if state.begin(Call::Read).is_some() {
            return Err(injected());
        }
        let file = state.file(&self.name)?;
        let start = usize::try_from(offset).unwrap();
        let bytes = file
            .current
            .get(start..start + buf.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(bytes);
        Ok(())
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut state = self.disk.state();
        let effect = state.begin(Call::Write);
        if let Some(Effect::Crash(_)) = effect {
            return Err(injected());
        }
        let data = if effect.is_some() {
            &buf[..buf.len() / 2]
        } else {
            buf
        };
        let file = state.file(&self.name)?;
        put(&mut file.current, offset, data);
        file.pending.push((offset, data.to_vec()));
        if effect.is_some() {
            return Err(injected());
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        let mut state = self.disk.state();
        let effect = state.begin(Call::Sync);
        let file = state.file(&self.name)?;
        let pending = std::mem::take(&mut file.pending);
        if effect.is_some() {
            // Lost: these writes never become durable.
            return Err(injected());
        }
        for (offset, data) in pending {
            put(&mut file.durable, offset, &data);
        }
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let mut state = self.disk.state();
        if state.begin(Call::Len).is_some() {
            return Err(injected());
        }
        Ok(state.file(&self.name)?.current.len() as u64)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        // The store never calls it.
        let mut state = self.disk.state();
        let file = state.file(&self.name)?;
        file.current.resize(usize::try_from(len).unwrap(), 0);
        Ok(())
    }
}

/// One dumped branch or snapshot: id, len, and every page kept.
pub type Dumped = (u64, PageNo, Vec<(PageNo, Box<Page>)>);

/// Every page of every live branch and snapshot, by id.
#[derive(Debug, PartialEq, Eq)]
pub struct Dump {
    pub branches: Vec<Dumped>,
    pub snapshots: Vec<Dumped>,
}

/// Reads the whole state of `store`. It lists the pages of a branch by
/// diffing it against an empty branch, and reads a snapshot through a
/// branch reset to it, so it hands out ids (nothing it does is committed).
pub fn dump(store: &mut DurableStore<MemDisk>) -> Result<Dump, StoreError> {
    let empty = store.create_branch()?;
    let read = |store: &mut DurableStore<MemDisk>, b: BranchId| {
        let len = store.len(b)?;
        let mut pages = Vec::new();
        for p in store.diff(b, empty)? {
            let mut buf = Box::new([0; PAGE_SIZE]);
            assert!(store.read(b, p, &mut buf)?, "diff listed page {p}");
            pages.push((p, buf));
        }
        Ok::<_, StoreError>((b.0, len, pages))
    };
    let mut branches = Vec::new();
    for b in store.branches() {
        if b != empty {
            branches.push(read(store, b)?);
        }
    }
    let mut snapshots = Vec::new();
    let temp = store.create_branch()?;
    for s in store.snapshots() {
        store.reset(temp, s)?;
        let (_, len, pages) = read(store, temp)?;
        snapshots.push((s.0, len, pages));
    }
    store.drop_branch(temp)?;
    store.drop_branch(empty)?;
    Ok(Dump {
        branches,
        snapshots,
    })
}

/// A page filled with `fill`, with its number in the first 4 bytes.
pub fn data(p: PageNo, fill: u8) -> Page {
    let mut page = [fill; PAGE_SIZE];
    page[..4].copy_from_slice(&p.to_le_bytes());
    page
}
