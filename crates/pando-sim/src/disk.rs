//! A simulated disk that keeps files in memory and injects faults from a seed.
//!
//! It follows the rules in [`pando::io`], in the worst way they allow:
//!
//! - **IO errors**: any operation can fail. A failed write may have written
//!   part of its data first.
//! - **Lost syncs**: a sync can fail, and then the writes since the last
//!   good sync never become durable, even after a later good sync. Reads
//!   still show them until a crash. This is how Linux behaves after an
//!   fsync error.
//! - **Crashes**: [`SimDisk::crash`] keeps the durable data and, of the
//!   writes that are not durable yet, a random subset. Each kept write may
//!   be torn: only a random prefix of it lands. A crash can also be armed to
//!   happen on a chosen operation, so it can hit the middle of any sequence.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use pando::io::{File, Storage, check_name};

use crate::rng::Rng;

/// How often each fault happens: the chance per operation, out of 1000.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Faults {
    /// An operation fails with an IO error.
    pub io_error: u32,
    /// A sync fails and the writes it should have made durable are lost.
    pub lost_sync: u32,
    /// A write that survives a crash lands only in part.
    pub torn_write: u32,
}

impl Faults {
    /// Rates picked by the seed, so some seeds see no faults and some see
    /// many.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "below(n) is less than n, which fits in a u32"
    )]
    pub fn random(rng: &mut Rng) -> Self {
        let mut rate = |max: u64| rng.below(max + 1) as u32;
        Self {
            io_error: rate(50),
            lost_sync: rate(100),
            torn_write: rate(1000),
        }
    }
}

/// A change to a file that is not durable yet.
#[derive(Debug, Clone)]
enum Change {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
}

#[derive(Debug, Default)]
struct FileState {
    /// What reads see.
    current: Vec<u8>,
    /// What survives a crash.
    durable: Vec<u8>,
    /// The changes since the last sync, in order.
    pending: Vec<Change>,
}

#[derive(Debug)]
struct State {
    files: BTreeMap<String, FileState>,
    rng: Rng,
    faults: Faults,
    /// The number of operations so far.
    ops: u64,
    /// Crash on this operation.
    crash_at: Option<u64>,
}

/// The simulated disk. Clones share the same files.
#[derive(Debug, Clone)]
pub struct SimDisk {
    state: Rc<RefCell<State>>,
}

/// An open file on a [`SimDisk`].
#[derive(Debug)]
pub struct SimFile {
    disk: SimDisk,
    name: String,
}

impl SimDisk {
    /// An empty disk. Its faults come from `rng`.
    #[must_use]
    pub fn new(rng: Rng, faults: Faults) -> Self {
        Self {
            state: Rc::new(RefCell::new(State {
                files: BTreeMap::new(),
                rng,
                faults,
                ops: 0,
                crash_at: None,
            })),
        }
    }

    /// Makes the disk crash on the operation `after` operations from now
    /// (1 is the next one). That operation fails and does nothing.
    pub fn arm_crash(&self, after: u64) {
        let mut state = self.state.borrow_mut();
        state.crash_at = Some(state.ops + after);
    }

    /// Cancels an armed crash that has not happened.
    pub fn disarm_crash(&self) {
        self.state.borrow_mut().crash_at = None;
    }

    /// Simulates a power loss now. See the module docs for what survives.
    pub fn crash(&self) {
        self.state.borrow_mut().crash();
    }

    /// A hash of every file's name, current bytes and durable bytes, to
    /// check that two runs did exactly the same.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let state = self.state.borrow();
        let mut hash = Fnv::new();
        for (name, file) in &state.files {
            hash.add(name.as_bytes());
            hash.add(&file.current);
            hash.add(&file.durable);
        }
        hash.finish()
    }

    /// Runs one operation on file `name`: counts it, crashes if armed,
    /// fails it at random, then calls `op`.
    fn with_file<T>(
        &self,
        name: &str,
        op: impl FnOnce(&mut FileState, &mut Rng, Faults) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut state = self.state.borrow_mut();
        state.begin()?;
        let State {
            files, rng, faults, ..
        } = &mut *state;
        let file = files
            .get_mut(name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no file {name:?}")))?;
        op(file, rng, *faults)
    }
}

impl State {
    /// The start of every operation.
    fn begin(&mut self) -> io::Result<()> {
        self.ops += 1;
        if self.crash_at == Some(self.ops) {
            self.crash();
            return Err(io::Error::other("simulated crash"));
        }
        if self.rng.chance(self.faults.io_error) {
            return Err(io::Error::other("simulated IO error"));
        }
        Ok(())
    }

    fn crash(&mut self) {
        self.crash_at = None;
        for file in self.files.values_mut() {
            for change in std::mem::take(&mut file.pending) {
                if self.rng.chance(500) {
                    continue;
                }
                match change {
                    Change::Write { offset, mut data } => {
                        if self.rng.chance(self.faults.torn_write) {
                            data.truncate(usize_of(self.rng.below(len_of(&data) + 1)));
                        }
                        write(&mut file.durable, offset, &data);
                    }
                    Change::SetLen(len) => file.durable.resize(usize_of(len), 0),
                }
            }
            file.current.clone_from(&file.durable);
        }
    }
}

impl Storage for SimDisk {
    type File = SimFile;

    fn open(&self, name: &str, create: bool) -> io::Result<SimFile> {
        check_name(name)?;
        let mut state = self.state.borrow_mut();
        state.begin()?;
        if create {
            state.files.entry(name.to_owned()).or_default();
        } else if !state.files.contains_key(name) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no file {name:?}"),
            ));
        }
        Ok(SimFile {
            disk: self.clone(),
            name: name.to_owned(),
        })
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        check_name(name)?;
        let mut state = self.state.borrow_mut();
        state.begin()?;
        state
            .files
            .remove(name)
            .map(drop)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no file {name:?}")))
    }
}

impl File for SimFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.disk.with_file(&self.name, |file, _, _| {
            let start = usize_of(offset);
            let bytes = file
                .current
                .get(start..start.saturating_add(buf.len()))
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            buf.copy_from_slice(bytes);
            Ok(())
        })
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.disk.with_file(&self.name, |file, rng, faults| {
            // A failed write may still have written a prefix.
            let failed = rng.chance(faults.io_error);
            let len = if failed {
                usize_of(rng.below(len_of(buf) + 1))
            } else {
                buf.len()
            };
            let data = buf[..len].to_vec();
            write(&mut file.current, offset, &data);
            file.pending.push(Change::Write { offset, data });
            if failed {
                return Err(io::Error::other("simulated IO error during write"));
            }
            Ok(())
        })
    }

    fn sync(&self) -> io::Result<()> {
        self.disk.with_file(&self.name, |file, rng, faults| {
            let pending = std::mem::take(&mut file.pending);
            if rng.chance(faults.lost_sync) {
                return Err(io::Error::other("simulated sync failure, writes lost"));
            }
            for change in pending {
                match change {
                    Change::Write { offset, data } => write(&mut file.durable, offset, &data),
                    Change::SetLen(len) => file.durable.resize(usize_of(len), 0),
                }
            }
            Ok(())
        })
    }

    fn len(&self) -> io::Result<u64> {
        self.disk
            .with_file(&self.name, |file, _, _| Ok(len_of(&file.current)))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.disk.with_file(&self.name, |file, _, _| {
            file.current.resize(usize_of(len), 0);
            file.pending.push(Change::SetLen(len));
            Ok(())
        })
    }
}

/// Writes `data` at `offset`, growing `bytes` with zeros if needed.
fn write(bytes: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let start = usize_of(offset);
    let end = start + data.len();
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[start..end].copy_from_slice(data);
}

/// Simulated files live in memory, so their sizes fit in a `usize`.
fn usize_of(n: u64) -> usize {
    usize::try_from(n).expect("a simulated file size fits in memory")
}

fn len_of(bytes: &[u8]) -> u64 {
    bytes.len() as u64
}

/// FNV-1a, a simple hash that is the same on every platform.
pub(crate) struct Fnv(u64);

impl Fnv {
    pub(crate) fn new() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }

    /// Adds `bytes`, prefixed by their length so that `ab`,`c` and `a`,`bc`
    /// hash differently.
    pub(crate) fn add(&mut self, bytes: &[u8]) {
        for byte in len_of(bytes).to_le_bytes().iter().chain(bytes) {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01B3);
        }
    }

    pub(crate) fn finish(&self) -> u64 {
        self.0
    }
}
