//! Model-based tests of the durable store: random sequences of every store
//! call, plus commits, reopens, crashes and commits that fail at a chosen
//! storage call, run against the durable store on an in-memory disk and
//! against the reference model. Every result must match, and after every
//! reopen the store must equal the model as of the last commit (or, after a
//! failed commit, as of the commit it was writing, if the store recovered
//! that one).
//!
//! The number of cases comes from `PROPTEST_CASES` (256 by default). The
//! nightly run, `cargo xtask model`, sets it to 100,000. A failure is shrunk
//! and its seed saved in `durable_model.proptest-regressions` next to this
//! file. Commit that file with the fix.

mod memdisk;
mod model;

use std::collections::BTreeSet;

use memdisk::{Crash, Effect, MemDisk};
use model::{ModelStore, page};
use pando::pagemap::{BranchId, Error, PAGE_SIZE, Page, PageNo, PageStore, SnapshotId};
use pando::store::Slot;
use pando::store::durable::{DurableStore, StoreError};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const FILE: &str = "store";

/// Names an id by the order it was handed out, as in `pagemap_model.rs`.
#[derive(Clone, Copy, Debug)]
enum Pick {
    Issued(usize),
    Unknown,
}

#[derive(Clone, Debug)]
enum Op {
    Create,
    Fork(Pick),
    Put(Pick, PageNo, u8),
    Get(Pick, PageNo),
    Len(Pick),
    Truncate(Pick, PageNo),
    Snapshot(Pick),
    Reset(Pick, Pick),
    DropBranch(Pick),
    DropSnapshot(Pick),
    Diff(Pick, Pick),
    Commit,
    /// Drop the store and open the file again.
    Reopen,
    /// Drop the store, crash the disk (keeping a random part of anything
    /// not synced), open again.
    Crash(u64),
    /// The next commit's storage call number `n` (from 0) fails. Then the
    /// disk crashes with the seed, or with `None` the store is reopened in
    /// the same process with no crash.
    FailCommit(u8, Option<u64>),
    /// Sets the page cache size, to test eviction and a cache that is off.
    Cache(usize),
}

fn page_no() -> impl Strategy<Value = PageNo> {
    prop_oneof![
        8 => 1..=6_u32,
        1 => Just(0),
        2 => prop::sample::select(&[255, 256, 257, 70_000, 20_000_000, PageNo::MAX][..]),
    ]
}

/// The pages every check reads.
const CHECKED_PAGES: &[PageNo] = &[
    0,
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    255,
    256,
    257,
    70_000,
    20_000_000,
    PageNo::MAX,
];

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        19 => (0..16_usize).prop_map(Pick::Issued),
        1 => Just(Pick::Unknown),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => Just(Op::Create),
        3 => pick().prop_map(Op::Fork),
        8 => (pick(), page_no(), 0..4_u8).prop_map(|(b, p, f)| Op::Put(b, p, f)),
        3 => (pick(), page_no()).prop_map(|(b, p)| Op::Get(b, p)),
        1 => pick().prop_map(Op::Len),
        2 => (pick(), page_no()).prop_map(|(b, p)| Op::Truncate(b, p)),
        3 => pick().prop_map(Op::Snapshot),
        3 => (pick(), pick()).prop_map(|(b, s)| Op::Reset(b, s)),
        1 => pick().prop_map(Op::DropBranch),
        1 => pick().prop_map(Op::DropSnapshot),
        2 => (pick(), pick()).prop_map(|(a, b)| Op::Diff(a, b)),
        4 => Just(Op::Commit),
        1 => Just(Op::Reopen),
        1 => any::<u64>().prop_map(Op::Crash),
        2 => (0..12_u8, prop::option::of(any::<u64>())).prop_map(|(n, s)| Op::FailCommit(n, s)),
        1 => prop::sample::select(&[0, 1, 3, 64][..]).prop_map(Op::Cache),
    ]
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), 1..64)
}

/// A failure with ids replaced by their place in the order handed out.
#[derive(Debug, PartialEq, Eq)]
enum Fail {
    UnknownBranch(Option<usize>),
    UnknownSnapshot(Option<usize>),
    PageZero,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Done,
    NewId,
    Page(Option<Box<Page>>),
    Len(PageNo),
    Diff(Vec<PageNo>),
    Failed(Fail),
}

const UNKNOWN: u64 = u64::MAX;

/// The model side as of one commit: the model, and which of the ids
/// handed out so far are live (their count is how many were handed out).
#[derive(Clone)]
struct Saved {
    model: ModelStore,
    branches: Vec<bool>,
    snapshots: Vec<bool>,
    generation: u64,
}

struct Run {
    disk: MemDisk,
    store: DurableStore<MemDisk>,
    cache: Option<usize>,
    /// The model now, and the liveness of its ids.
    now: Saved,
    /// The model as of the last commit.
    committed: Saved,
    /// Ids handed out, in order, by the model and by the store.
    model_branches: Vec<BranchId>,
    model_snapshots: Vec<SnapshotId>,
    real_branches: Vec<BranchId>,
    real_snapshots: Vec<SnapshotId>,
}

fn pick_id<T: Copy>(ids: &[T], pick: Pick, unknown: T) -> T {
    match pick {
        Pick::Issued(n) if !ids.is_empty() => ids[n % ids.len()],
        _ => unknown,
    }
}

fn place<T: PartialEq>(ids: &[T], id: &T) -> Option<usize> {
    ids.iter().position(|x| x == id)
}

impl Run {
    fn new() -> Self {
        let disk = MemDisk::new();
        let store = DurableStore::create(disk.clone(), FILE).unwrap();
        let empty = Saved {
            model: ModelStore::default(),
            branches: Vec::new(),
            snapshots: Vec::new(),
            generation: 0,
        };
        Self {
            disk,
            store,
            cache: None,
            now: empty.clone(),
            committed: empty,
            model_branches: Vec::new(),
            model_snapshots: Vec::new(),
            real_branches: Vec::new(),
            real_snapshots: Vec::new(),
        }
    }

    fn ids(&self, b: Pick) -> (BranchId, BranchId) {
        (
            pick_id(&self.model_branches, b, BranchId(UNKNOWN)),
            pick_id(&self.real_branches, b, BranchId(UNKNOWN)),
        )
    }

    fn snaps(&self, s: Pick) -> (SnapshotId, SnapshotId) {
        (
            pick_id(&self.model_snapshots, s, SnapshotId(UNKNOWN)),
            pick_id(&self.real_snapshots, s, SnapshotId(UNKNOWN)),
        )
    }

    fn model_fail(&self, e: &Error) -> Fail {
        match e {
            Error::UnknownBranch(id) => Fail::UnknownBranch(place(&self.model_branches, id)),
            Error::UnknownSnapshot(id) => Fail::UnknownSnapshot(place(&self.model_snapshots, id)),
            Error::PageZero => Fail::PageZero,
        }
    }

    fn model_outcome<T>(&self, r: Result<T, Error>, ok: impl FnOnce(T) -> Outcome) -> Outcome {
        match r {
            Ok(v) => ok(v),
            Err(e) => Outcome::Failed(self.model_fail(&e)),
        }
    }

    fn real_outcome<T>(
        &self,
        r: Result<T, StoreError>,
        ok: impl FnOnce(T) -> Outcome,
    ) -> Result<Outcome, String> {
        match r {
            Ok(v) => Ok(ok(v)),
            Err(StoreError::Page(e)) => Ok(Outcome::Failed(match e {
                Error::UnknownBranch(id) => Fail::UnknownBranch(place(&self.real_branches, &id)),
                Error::UnknownSnapshot(id) => {
                    Fail::UnknownSnapshot(place(&self.real_snapshots, &id))
                }
                Error::PageZero => Fail::PageZero,
            })),
            Err(e) => Err(format!("the store failed: {e}")),
        }
    }

    fn model_read(&self, b: BranchId, p: PageNo) -> Outcome {
        let r = self.now.model.get(b, p);
        self.model_outcome(r, |d| Outcome::Page(d.map(|d| Box::new(*d))))
    }

    fn real_read(&self, b: BranchId, p: PageNo) -> Result<Outcome, String> {
        let mut buf = Box::new([0xAA; PAGE_SIZE]);
        let r = self.store.read(b, p, &mut buf);
        if matches!(r, Ok(false)) && buf.iter().any(|&x| x != 0) {
            return Err(format!("read of missing page {p} did not zero the buffer"));
        }
        self.real_outcome(r, |found| Outcome::Page(found.then_some(buf)))
    }

    /// Runs one store call that hands out an id on both sides.
    fn id_call(&mut self, op: &Op) -> Result<(Outcome, Outcome), String> {
        Ok(match *op {
            Op::Create => {
                let want = self.now.model.create_branch();
                let got = self.store.create_branch().map_err(|e| e.to_string())?;
                self.new_branch(want, got)?;
                (Outcome::NewId, Outcome::NewId)
            }
            Op::Fork(b) => {
                let (m, r) = self.ids(b);
                let want = self.now.model.fork(m);
                let got = self.store.fork(r);
                if let (Ok(want), Ok(got)) = (&want, &got) {
                    self.new_branch(*want, *got)?;
                }
                (
                    self.model_outcome(want, |_| Outcome::NewId),
                    self.real_outcome(got, |_| Outcome::NewId)?,
                )
            }
            Op::Snapshot(b) => {
                let (m, r) = self.ids(b);
                let want = self.now.model.snapshot(m);
                let got = self.store.snapshot(r);
                if let (Ok(want), Ok(got)) = (&want, &got) {
                    self.new_snapshot(*want, *got)?;
                }
                (
                    self.model_outcome(want, |_| Outcome::NewId),
                    self.real_outcome(got, |_| Outcome::NewId)?,
                )
            }
            _ => unreachable!("not a call that hands out an id"),
        })
    }

    /// Runs one store call on both sides. Returns both outcomes.
    fn call(&mut self, op: &Op) -> Result<(Outcome, Outcome), String> {
        let done = |()| Outcome::Done;
        Ok(match *op {
            Op::Create | Op::Fork(_) | Op::Snapshot(_) => self.id_call(op)?,
            Op::Put(b, p, fill) => {
                let (m, r) = self.ids(b);
                let data = page(p, fill);
                let want = self.now.model.put(m, p, &data);
                let got = self.store.write(r, p, &data);
                (
                    self.model_outcome(want, done),
                    self.real_outcome(got, done)?,
                )
            }
            Op::Get(b, p) => {
                let (m, r) = self.ids(b);
                (self.model_read(m, p), self.real_read(r, p)?)
            }
            Op::Len(b) => {
                let (m, r) = self.ids(b);
                let want = self.now.model.len(m);
                let got = self.store.len(r);
                (
                    self.model_outcome(want, Outcome::Len),
                    self.real_outcome(got, Outcome::Len)?,
                )
            }
            Op::Truncate(b, p) => {
                let (m, r) = self.ids(b);
                let want = self.now.model.truncate(m, p);
                let got = self.store.truncate(r, p);
                (
                    self.model_outcome(want, done),
                    self.real_outcome(got, done)?,
                )
            }
            Op::Reset(b, s) => {
                let ((mb, rb), (ms, rs)) = (self.ids(b), self.snaps(s));
                let want = self.now.model.reset(mb, ms);
                let got = self.store.reset(rb, rs);
                (
                    self.model_outcome(want, done),
                    self.real_outcome(got, done)?,
                )
            }
            Op::DropBranch(b) => {
                let (m, r) = self.ids(b);
                let want = self.now.model.drop_branch(m);
                if want.is_ok() {
                    let i = place(&self.model_branches, &m).unwrap();
                    self.now.branches[i] = false;
                }
                let got = self.store.drop_branch(r);
                (
                    self.model_outcome(want, done),
                    self.real_outcome(got, done)?,
                )
            }
            Op::DropSnapshot(s) => {
                let (m, r) = self.snaps(s);
                let want = self.now.model.drop_snapshot(m);
                if want.is_ok() {
                    let i = place(&self.model_snapshots, &m).unwrap();
                    self.now.snapshots[i] = false;
                }
                let got = self.store.drop_snapshot(r);
                (
                    self.model_outcome(want, done),
                    self.real_outcome(got, done)?,
                )
            }
            Op::Diff(a, b) => {
                let ((ma, ra), (mb, rb)) = (self.ids(a), self.ids(b));
                let want = self.now.model.diff(ma, mb);
                let got = self.store.diff(ra, rb);
                (
                    self.model_outcome(want, Outcome::Diff),
                    self.real_outcome(got, Outcome::Diff)?,
                )
            }
            Op::Commit | Op::Reopen | Op::Crash(_) | Op::FailCommit(..) | Op::Cache(_) => {
                unreachable!("not a store call")
            }
        })
    }

    fn new_branch(&mut self, want: BranchId, got: BranchId) -> Result<(), String> {
        if got.0 == UNKNOWN || self.real_branches.contains(&got) {
            return Err(format!("{got:?} was handed out twice"));
        }
        self.model_branches.push(want);
        self.real_branches.push(got);
        self.now.branches.push(true);
        Ok(())
    }

    fn new_snapshot(&mut self, want: SnapshotId, got: SnapshotId) -> Result<(), String> {
        if got.0 == UNKNOWN || self.real_snapshots.contains(&got) {
            return Err(format!("{got:?} was handed out twice"));
        }
        self.model_snapshots.push(want);
        self.real_snapshots.push(got);
        self.now.snapshots.push(true);
        Ok(())
    }

    fn step(&mut self, n: usize, op: &Op) -> Result<(), String> {
        let at = |what: String| format!("op {n} {op:?}: {what}");
        match *op {
            Op::Commit => {
                let g = self.store.commit().map_err(|e| at(e.to_string()))?;
                self.committed(g.0).map_err(at)
            }
            Op::Reopen => self.reopen(None).map_err(at),
            Op::Crash(seed) => {
                self.disk.crash(Crash::Random(seed));
                self.reopen(None).map_err(at)
            }
            Op::FailCommit(call, crash) => self.fail_commit(call, crash).map_err(at),
            Op::Cache(slots) => {
                self.cache = Some(slots);
                self.store.set_cache_capacity(slots);
                Ok(())
            }
            _ => {
                let (want, got) = self.call(op).map_err(at)?;
                if want == got {
                    Ok(())
                } else {
                    Err(at(format!("model gave {want:?}, store gave {got:?}")))
                }
            }
        }
    }

    fn committed(&mut self, g: u64) -> Result<(), String> {
        if g != self.committed.generation + 1 {
            return Err(format!(
                "commit gave generation {g}, expected {}",
                self.committed.generation + 1
            ));
        }
        self.now.generation = g;
        self.committed = self.now.clone();
        self.check_counts()
    }

    /// The reference counts the store keeps must equal the ones a fresh
    /// open rebuilds from the file, slot by slot.
    fn check_counts(&self) -> Result<(), String> {
        let fresh = DurableStore::open(self.disk.clone(), FILE).map_err(|e| e.to_string())?;
        let (kept, rebuilt) = (self.store.space(), fresh.space());
        if kept.stats() != rebuilt.stats() {
            return Err(format!(
                "space {:?}, rebuilt {:?}",
                kept.stats(),
                rebuilt.stats()
            ));
        }
        for slot in (0..kept.slot_count()).map(Slot) {
            if kept.refs(slot) != rebuilt.refs(slot) {
                return Err(format!(
                    "{slot:?}: {} refs, rebuilt {}",
                    kept.refs(slot),
                    rebuilt.refs(slot)
                ));
            }
        }
        Ok(())
    }

    fn fail_commit(&mut self, call: u8, crash: Option<u64>) -> Result<(), String> {
        let mut attempted = self.now.clone();
        attempted.generation += 1;
        self.disk.arm(None, u64::from(call), Effect::Fail);
        let result = self.store.commit();
        self.disk.disarm();
        match result {
            Ok(g) => return self.committed(g.0),
            Err(StoreError::Io(_)) => {}
            Err(e) => return Err(format!("the failed commit gave {e}")),
        }
        if !self.store.is_poisoned() {
            return Err("a failed commit did not poison the store".to_owned());
        }
        for result in [
            self.store.create_branch().map(drop),
            self.store.commit().map(drop),
            self.store.diff(BranchId(0), BranchId(0)).map(drop),
        ] {
            if !matches!(result, Err(StoreError::Poisoned)) {
                return Err(format!("a poisoned store gave {result:?}"));
            }
        }
        if let Some(seed) = crash {
            self.disk.crash(Crash::Random(seed));
        }
        self.reopen(Some(attempted))
    }

    /// Opens the store again. It must hold the committed state, or the
    /// attempted one if a commit failed and the store recovered it.
    fn reopen(&mut self, attempted: Option<Saved>) -> Result<(), String> {
        self.store =
            DurableStore::open(self.disk.clone(), FILE).map_err(|e| format!("open: {e}"))?;
        if let Some(slots) = self.cache {
            self.store.set_cache_capacity(slots);
        }
        let g = self.store.generation().0;
        let saved = match attempted {
            _ if g == self.committed.generation => self.committed.clone(),
            Some(attempted) if g == attempted.generation => attempted,
            _ => return Err(format!("open recovered generation {g}")),
        };
        self.now = saved.clone();
        self.committed = saved;
        self.model_branches.truncate(self.now.branches.len());
        self.real_branches.truncate(self.now.branches.len());
        self.model_snapshots.truncate(self.now.snapshots.len());
        self.real_snapshots.truncate(self.now.snapshots.len());
        self.check_all()
    }

    /// Checks the live ids, then every page of every live branch, then
    /// every snapshot through a fresh branch reset to it.
    fn check_all(&mut self) -> Result<(), String> {
        let live = |ids: &[BranchId], alive: &[bool]| -> BTreeSet<BranchId> {
            ids.iter()
                .zip(alive)
                .filter(|x| *x.1)
                .map(|x| *x.0)
                .collect()
        };
        let want = live(&self.real_branches, &self.now.branches);
        let got: BTreeSet<_> = self.store.branches().into_iter().collect();
        if want != got {
            return Err(format!("live branches {got:?}, expected {want:?}"));
        }
        let want: BTreeSet<SnapshotId> = self
            .real_snapshots
            .iter()
            .zip(&self.now.snapshots)
            .filter(|x| *x.1)
            .map(|x| *x.0)
            .collect();
        let got: BTreeSet<_> = self.store.snapshots().into_iter().collect();
        if want != got {
            return Err(format!("live snapshots {got:?}, expected {want:?}"));
        }
        for i in 0..self.model_branches.len() {
            self.check_branch(i, "branch")?;
        }
        for s in 0..self.model_snapshots.len() {
            self.step(usize::MAX, &Op::Create)?;
            let fresh = self.model_branches.len() - 1;
            self.step(usize::MAX, &Op::Reset(Pick::Issued(fresh), Pick::Issued(s)))?;
            self.check_branch(fresh, &format!("snapshot {s} in"))?;
            self.step(usize::MAX, &Op::DropBranch(Pick::Issued(fresh)))?;
        }
        Ok(())
    }

    fn check_branch(&self, i: usize, what: &str) -> Result<(), String> {
        let (m, r) = (self.model_branches[i], self.real_branches[i]);
        let want = self.model_outcome(self.now.model.len(m), Outcome::Len);
        let got = self.real_outcome(self.store.len(r), Outcome::Len)?;
        if want != got {
            return Err(format!("{what} {i}: len {want:?} vs {got:?}"));
        }
        for &p in CHECKED_PAGES {
            let (want, got) = (self.model_read(m, p), self.real_read(r, p)?);
            if want != got {
                return Err(format!(
                    "{what} {i}, page {p}: model gave {want:?}, store gave {got:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Runs `ops`, then commits, reopens and checks everything.
fn check(ops: &[Op]) -> Result<(), String> {
    let mut run = Run::new();
    for (n, op) in ops.iter().enumerate() {
        run.step(n, op)?;
    }
    run.check_all()?;
    run.step(usize::MAX, &Op::Commit)?;
    run.step(usize::MAX, &Op::Reopen)
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(
            FileFailurePersistence::WithSource("proptest-regressions"),
        )),
        ..ProptestConfig::default()
    })]

    #[test]
    fn durable_store_matches_the_model(ops in ops()) {
        check(&ops).map_err(TestCaseError::fail)?;
    }
}

/// Short sequences worth keeping as plain tests.
#[test]
fn fixed_sequences_match_the_model() {
    use Pick::{Issued, Unknown};
    let cases = [
        // A commit, then changes that a reopen must forget.
        vec![
            Op::Create,
            Op::Put(Issued(0), 1, 1),
            Op::Commit,
            Op::Put(Issued(0), 1, 2),
            Op::Fork(Issued(0)),
            Op::Snapshot(Issued(1)),
            Op::Reopen,
            Op::Get(Issued(0), 1),
            Op::Create,
        ],
        // Tall trees on disk, truncated after a reopen.
        vec![
            Op::Create,
            Op::Put(Issued(0), PageNo::MAX, 1),
            Op::Put(Issued(0), 20_000_000, 2),
            Op::Put(Issued(0), 2, 3),
            Op::Snapshot(Issued(0)),
            Op::Commit,
            Op::Reopen,
            Op::Truncate(Issued(0), 256),
            Op::Diff(Issued(0), Unknown),
            Op::Commit,
            Op::Crash(7),
            Op::Reset(Issued(0), Issued(0)),
            Op::Diff(Issued(0), Issued(0)),
        ],
        // A failed superblock sync, a reopen in the same process, then a
        // commit and a crash.
        vec![
            Op::Create,
            Op::Put(Issued(0), 1, 1),
            Op::Commit,
            Op::Put(Issued(0), 1, 2),
            Op::FailCommit(3, None),
            Op::Put(Issued(0), 2, 3),
            Op::Commit,
            Op::Crash(1),
        ],
        // A cache of one slot and no cache at all.
        vec![
            Op::Create,
            Op::Put(Issued(0), 1, 1),
            Op::Put(Issued(0), 70_000, 1),
            Op::Commit,
            Op::Cache(1),
            Op::Reopen,
            Op::Get(Issued(0), 70_000),
            Op::Cache(0),
            Op::Diff(Issued(0), Issued(0)),
        ],
    ];
    for ops in cases {
        check(&ops).unwrap();
    }
}
