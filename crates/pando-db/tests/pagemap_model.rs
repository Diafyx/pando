//! Model-based tests of the page store: random sequences of operations run
//! against the store under test and the reference model, and every result
//! must match.
//!
//! The number of cases comes from `PROPTEST_CASES` (256 by default). The
//! nightly run, `cargo xtask model`, sets it to 100,000. A failure is shrunk
//! to a short sequence and its seed is saved in
//! `pagemap_model.proptest-regressions` next to this file. Commit that file
//! with the fix, so every later run tries the seed first.

mod model;

use std::collections::BTreeMap;

use model::{ModelStore, page};
use pando::pagemap::{BranchId, Error, Page, PageNo, PageStore, SnapshotId};
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, RngAlgorithm, TestError, TestRng, TestRunner};

/// The store under test. Change this line to test another store.
type Real = pando::pagemap::RadixMap;

/// Names an id by the order it was handed out, so the same operation can
/// name the matching ids in two stores that number them differently.
#[derive(Clone, Copy, Debug)]
enum Pick {
    /// One of the ids handed out so far, live or dropped: number `n` modulo
    /// how many there are. Shrinking moves it toward the first id.
    Issued(usize),
    /// An id that was never handed out.
    Unknown,
}

/// One page store call.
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
}

/// Page numbers: mostly small, plus 0 and numbers that need a taller tree.
fn page_no() -> impl Strategy<Value = PageNo> {
    prop_oneof![
        8 => 1..=6_u32,
        1 => Just(0),
        2 => prop::sample::select(&[255, 256, 257, 70_000, 20_000_000, PageNo::MAX][..]),
    ]
}

/// The pages the final check reads in every branch.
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
    ]
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), 1..64)
}

/// A failure with its ids replaced by their place in the order handed out,
/// so failures from two stores compare. `None` is an id never handed out.
#[derive(Debug, PartialEq, Eq)]
enum Fail {
    UnknownBranch(Option<usize>),
    UnknownSnapshot(Option<usize>),
    PageZero,
}

/// What one call returned, in a form that compares across stores.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Done,
    NewId,
    Page(Option<Box<Page>>),
    Len(PageNo),
    Diff(Vec<PageNo>),
    Failed(Fail),
}

/// An id that no store hands out in a test this short.
const UNKNOWN: u64 = u64::MAX;

/// One store and the ids it handed out, in order.
struct Side<S> {
    store: S,
    branches: Vec<BranchId>,
    snapshots: Vec<SnapshotId>,
}

impl<S: PageStore + Default> Side<S> {
    fn new() -> Self {
        Self {
            store: S::default(),
            branches: Vec::new(),
            snapshots: Vec::new(),
        }
    }

    fn branch(&self, pick: Pick) -> BranchId {
        match pick {
            Pick::Issued(n) if !self.branches.is_empty() => self.branches[n % self.branches.len()],
            _ => BranchId(UNKNOWN),
        }
    }

    fn snap(&self, pick: Pick) -> SnapshotId {
        match pick {
            Pick::Issued(n) if !self.snapshots.is_empty() => {
                self.snapshots[n % self.snapshots.len()]
            }
            _ => SnapshotId(UNKNOWN),
        }
    }

    fn fail(&self, error: &Error) -> Fail {
        match error {
            Error::UnknownBranch(id) => {
                Fail::UnknownBranch(self.branches.iter().position(|b| b == id))
            }
            Error::UnknownSnapshot(id) => {
                Fail::UnknownSnapshot(self.snapshots.iter().position(|s| s == id))
            }
            Error::PageZero => Fail::PageZero,
        }
    }

    fn outcome<T>(&self, result: Result<T, Error>, ok: impl FnOnce(T) -> Outcome) -> Outcome {
        match result {
            Ok(value) => ok(value),
            Err(error) => Outcome::Failed(self.fail(&error)),
        }
    }

    /// Runs one operation. A new id is recorded only by [`Pair::step`], once
    /// both stores agree that the call succeeded.
    fn apply(&mut self, op: &Op) -> (Outcome, Option<NewId>) {
        let done = |()| Outcome::Done;
        match *op {
            Op::Create => {
                let id = self.store.create_branch();
                (Outcome::NewId, Some(NewId::Branch(id)))
            }
            Op::Fork(b) => match self.store.fork(self.branch(b)) {
                Ok(id) => (Outcome::NewId, Some(NewId::Branch(id))),
                Err(e) => (Outcome::Failed(self.fail(&e)), None),
            },
            Op::Snapshot(b) => match self.store.snapshot(self.branch(b)) {
                Ok(id) => (Outcome::NewId, Some(NewId::Snapshot(id))),
                Err(e) => (Outcome::Failed(self.fail(&e)), None),
            },
            Op::Put(b, p, fill) => {
                let r = self.store.put(self.branch(b), p, &page(p, fill));
                (self.outcome(r, done), None)
            }
            Op::Get(b, p) => (self.read(self.branch(b), p), None),
            Op::Len(b) => {
                let r = self.store.len(self.branch(b));
                (self.outcome(r, Outcome::Len), None)
            }
            Op::Truncate(b, p) => {
                let r = self.store.truncate(self.branch(b), p);
                (self.outcome(r, done), None)
            }
            Op::Reset(b, s) => {
                let r = self.store.reset(self.branch(b), self.snap(s));
                (self.outcome(r, done), None)
            }
            Op::DropBranch(b) => {
                let r = self.store.drop_branch(self.branch(b));
                (self.outcome(r, done), None)
            }
            Op::DropSnapshot(s) => {
                let r = self.store.drop_snapshot(self.snap(s));
                (self.outcome(r, done), None)
            }
            Op::Diff(a, b) => {
                let r = self.store.diff(self.branch(a), self.branch(b));
                (self.outcome(r, Outcome::Diff), None)
            }
        }
    }

    fn read(&self, branch: BranchId, p: PageNo) -> Outcome {
        let r = self.store.get(branch, p);
        self.outcome(r, |data| Outcome::Page(data.map(|d| Box::new(*d))))
    }

    /// Records a new id, and fails if the store handed it out before.
    fn record(&mut self, id: NewId) -> Result<(), String> {
        let reused = match id {
            NewId::Branch(id) => {
                let reused = id.0 == UNKNOWN || self.branches.contains(&id);
                self.branches.push(id);
                reused
            }
            NewId::Snapshot(id) => {
                let reused = id.0 == UNKNOWN || self.snapshots.contains(&id);
                self.snapshots.push(id);
                reused
            }
        };
        if reused {
            Err(format!("{id:?} was handed out twice"))
        } else {
            Ok(())
        }
    }
}

/// An id a call handed out.
#[derive(Clone, Copy, Debug)]
enum NewId {
    Branch(BranchId),
    Snapshot(SnapshotId),
}

/// The model and the store under test, driven in step.
struct Pair<M, S> {
    model: Side<M>,
    real: Side<S>,
}

impl<M: PageStore + Default, S: PageStore + Default> Pair<M, S> {
    fn step(&mut self, n: usize, op: &Op) -> Result<(), String> {
        let (want, want_id) = self.model.apply(op);
        let (got, got_id) = self.real.apply(op);
        if want != got {
            return Err(format!(
                "op {n} {op:?}: model gave {want:?}, store gave {got:?}"
            ));
        }
        if let (Some(want_id), Some(got_id)) = (want_id, got_id) {
            self.model.record(want_id)?;
            self.real.record(got_id)?;
        }
        Ok(())
    }

    /// Reads every checked page of every branch, live or dropped, then
    /// resets a new branch to each snapshot and reads that too.
    fn check_all(&mut self) -> Result<(), String> {
        let branches = self.model.branches.len();
        for i in 0..branches {
            self.check_branch(i, "branch")?;
        }
        for s in 0..self.model.snapshots.len() {
            self.step(usize::MAX, &Op::Create)?;
            let fresh = self.model.branches.len() - 1;
            self.step(usize::MAX, &Op::Reset(Pick::Issued(fresh), Pick::Issued(s)))?;
            self.check_branch(fresh, &format!("snapshot {s} in"))?;
            self.step(usize::MAX, &Op::DropBranch(Pick::Issued(fresh)))?;
        }
        Ok(())
    }

    fn check_branch(&self, i: usize, what: &str) -> Result<(), String> {
        let (model, real) = (self.model.branches[i], self.real.branches[i]);
        let want = self
            .model
            .outcome(self.model.store.len(model), Outcome::Len);
        let got = self.real.outcome(self.real.store.len(real), Outcome::Len);
        if want != got {
            return Err(format!("final check, {what} {i}: len {want:?} vs {got:?}"));
        }
        for &p in CHECKED_PAGES {
            let (want, got) = (self.model.read(model, p), self.real.read(real, p));
            if want != got {
                return Err(format!(
                    "final check, {what} {i}, page {p}: model gave {want:?}, store gave {got:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Runs `ops` against the model `M` and the store `S`, and returns the first
/// difference.
fn check<M: PageStore + Default, S: PageStore + Default>(ops: &[Op]) -> Result<(), String> {
    let mut pair = Pair::<M, S> {
        model: Side::new(),
        real: Side::new(),
    };
    for (n, op) in ops.iter().enumerate() {
        pair.step(n, op)?;
    }
    pair.check_all()
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(
            FileFailurePersistence::WithSource("proptest-regressions"),
        )),
        ..ProptestConfig::default()
    })]

    #[test]
    fn store_matches_the_model(ops in ops()) {
        check::<ModelStore, Real>(&ops).map_err(TestCaseError::fail)?;
    }
}

/// A store with a bug: a fork shares its pages with the branch it came
/// from, so writing to one changes the other. Used only to show that the
/// harness catches such a bug.
#[derive(Default)]
struct SharedFork {
    inner: ModelStore,
    /// Forks and the branch whose pages they really use.
    alias: BTreeMap<BranchId, BranchId>,
}

impl SharedFork {
    fn real(&self, branch: BranchId) -> BranchId {
        self.alias.get(&branch).copied().unwrap_or(branch)
    }
}

impl PageStore for SharedFork {
    fn create_branch(&mut self) -> BranchId {
        self.inner.create_branch()
    }
    fn fork(&mut self, from: BranchId) -> Result<BranchId, Error> {
        let target = self.real(from);
        self.inner
            .len(target)
            .map_err(|_| Error::UnknownBranch(from))?;
        let id = self.inner.create_branch();
        self.alias.insert(id, target);
        Ok(id)
    }
    fn get(&self, branch: BranchId, page: PageNo) -> Result<Option<&Page>, Error> {
        self.inner.get(self.real(branch), page)
    }
    fn put(&mut self, branch: BranchId, page: PageNo, data: &Page) -> Result<(), Error> {
        self.inner.put(self.real(branch), page, data)
    }
    fn len(&self, branch: BranchId) -> Result<PageNo, Error> {
        self.inner.len(self.real(branch))
    }
    fn truncate(&mut self, branch: BranchId, pages: PageNo) -> Result<(), Error> {
        self.inner.truncate(self.real(branch), pages)
    }
    fn snapshot(&mut self, branch: BranchId) -> Result<SnapshotId, Error> {
        self.inner.snapshot(self.real(branch))
    }
    fn reset(&mut self, branch: BranchId, to: SnapshotId) -> Result<(), Error> {
        self.inner.reset(self.real(branch), to)
    }
    fn drop_branch(&mut self, branch: BranchId) -> Result<(), Error> {
        self.alias.remove(&branch);
        self.inner.drop_branch(branch)
    }
    fn drop_snapshot(&mut self, snapshot: SnapshotId) -> Result<(), Error> {
        self.inner.drop_snapshot(snapshot)
    }
    fn diff(&self, a: BranchId, b: BranchId) -> Result<Vec<PageNo>, Error> {
        self.inner.diff(self.real(a), self.real(b))
    }
}

/// The harness must catch [`SharedFork`] and shrink the failure to a short
/// sequence. This runs a fixed number of cases from a fixed seed, whatever
/// `PROPTEST_CASES` says, and saves no regression seed.
#[test]
fn harness_catches_a_fork_that_shares_pages() {
    let config = ProptestConfig {
        cases: 1000,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let result = runner.run(&ops(), |ops| {
        check::<ModelStore, SharedFork>(&ops).map_err(TestCaseError::fail)
    });
    match result {
        Err(TestError::Fail(reason, ops)) => {
            println!("caught: {reason}\nshrunk to {ops:#?}");
            assert!(ops.len() <= 6, "shrinking left {} ops", ops.len());
        }
        other => panic!("the harness missed the shared fork: {other:?}"),
    }
}

/// Short sequences worth keeping as plain tests: each one hits a rule that
/// is easy to get wrong.
#[test]
fn fixed_sequences_match_the_model() {
    use Pick::{Issued, Unknown};
    let fork_isolation = vec![
        Op::Create,
        Op::Put(Issued(0), 1, 1),
        Op::Fork(Issued(0)),
        Op::Put(Issued(1), 1, 2),
        Op::Diff(Issued(0), Issued(1)),
    ];
    // The shared fork fails this one, so it is a real check.
    assert!(check::<ModelStore, SharedFork>(&fork_isolation).is_err());
    let cases = [
        fork_isolation,
        // A snapshot resets into a branch it did not come from.
        vec![
            Op::Create,
            Op::Put(Issued(0), 70_000, 3),
            Op::Snapshot(Issued(0)),
            Op::Create,
            Op::Reset(Issued(1), Issued(0)),
            Op::Len(Issued(1)),
            Op::Diff(Issued(0), Issued(1)),
        ],
        // Tall pages, an all-zero page, then a truncate back to a short tree.
        vec![
            Op::Create,
            Op::Put(Issued(0), PageNo::MAX, 1),
            Op::Put(Issued(0), 20_000_000, 2),
            Op::Put(Issued(0), 2, 0),
            Op::Truncate(Issued(0), 256),
            Op::Len(Issued(0)),
        ],
        // Calls on dropped and unknown ids fail the same way.
        vec![
            Op::Create,
            Op::Snapshot(Issued(0)),
            Op::DropBranch(Issued(0)),
            Op::DropSnapshot(Issued(0)),
            Op::Put(Issued(0), 1, 1),
            Op::Reset(Unknown, Issued(0)),
            Op::Diff(Issued(0), Unknown),
            Op::Get(Unknown, 0),
            Op::Fork(Issued(0)),
        ],
    ];
    for ops in cases {
        check::<ModelStore, Real>(&ops).unwrap();
    }
}
