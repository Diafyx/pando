//! Model-based tests of the slot allocator: random sequences of calls run
//! against [`Space`] and a simple reference model that keeps, for the newest
//! durable generation, the exact set of slots it reaches.
//!
//! The key checks after every call: `alloc` never returns a slot the newest
//! durable generation reaches or a live slot, and every count, error and
//! statistic matches the model. After each commit and each reopen, a
//! `Space` rebuilt from the model's durable state must behave the same as
//! the one under test.
//!
//! The number of cases comes from `PROPTEST_CASES` (256 by default). The
//! nightly run, `cargo xtask model`, sets it to 100,000.

use std::collections::{BTreeMap, BTreeSet};

use pando::store::space::{Space, SpaceError, SpaceStats};
use pando::store::{Generation, Slot};
use proptest::prelude::*;

/// Names a slot for one call.
#[derive(Clone, Copy, Debug)]
enum Pick {
    /// The live slot number `n` modulo how many are live, or slot 2 when
    /// none is.
    Live(usize),
    /// Slot `n` modulo the slot count plus 3: superblocks, free, waiting and
    /// live slots, and slots past the end of the file.
    Any(u64),
}

/// One call, or a reopen of the store.
#[derive(Clone, Debug)]
enum Op {
    Alloc,
    AddRef(Pick),
    Release(Pick),
    /// Commit: the generation being built is durable.
    Durable,
    /// `durable` with a generation that is not the one being built.
    DurableWrong(bool),
    /// A commit failed.
    Abandon,
    /// The store is reopened from disk: rebuild from the durable state.
    Reopen,
}

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        4 => (0..64_usize).prop_map(Pick::Live),
        1 => (0..64_u64).prop_map(Pick::Any),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => Just(Op::Alloc),
        4 => pick().prop_map(Op::AddRef),
        7 => pick().prop_map(Op::Release),
        3 => Just(Op::Durable),
        1 => any::<bool>().prop_map(Op::DurableWrong),
        1 => Just(Op::Abandon),
        2 => Just(Op::Reopen),
    ]
}

/// The reference model.
#[derive(Clone, Debug)]
struct Model {
    /// References per live slot in the state being built.
    live: BTreeMap<u64, u32>,
    /// References per slot in the newest durable generation: exactly the
    /// slots it reaches.
    durable: BTreeMap<u64, u32>,
    /// The newest durable generation.
    generation: u64,
    /// The slot count its superblock holds.
    durable_slots: u64,
    /// Slots in the file now.
    slots: u64,
    poisoned: bool,
}

impl Model {
    fn new() -> Self {
        Self {
            live: BTreeMap::new(),
            durable: BTreeMap::new(),
            generation: 0,
            durable_slots: 2,
            slots: 2,
            poisoned: false,
        }
    }

    fn slot(&self, pick: Pick) -> Slot {
        match pick {
            Pick::Live(n) => Slot(
                self.live
                    .keys()
                    .nth(n % self.live.len().max(1))
                    .map_or(2, |&s| s),
            ),
            Pick::Any(n) => Slot(n % (self.slots + 3)),
        }
    }

    /// The error a call on `slot` must give, if any.
    fn check(&self, slot: Slot) -> Result<(), SpaceError> {
        if self.poisoned {
            Err(SpaceError::Poisoned)
        } else if slot.0 < 2 {
            Err(SpaceError::Reserved(slot))
        } else if slot.0 >= self.slots {
            Err(SpaceError::OutOfRange {
                slot,
                slot_count: self.slots,
            })
        } else if !self.live.contains_key(&slot.0) {
            Err(SpaceError::NotLive(slot))
        } else {
            Ok(())
        }
    }

    /// Slots no durable generation reaches and nothing live holds.
    fn free(&self) -> BTreeSet<u64> {
        (2..self.slots)
            .filter(|s| !self.live.contains_key(s) && !self.durable.contains_key(s))
            .collect()
    }

    fn stats(&self) -> SpaceStats {
        let waiting = self
            .durable
            .keys()
            .filter(|s| !self.live.contains_key(s))
            .count() as u64;
        SpaceStats {
            live: self.live.len() as u64,
            free: self.free().len() as u64,
            waiting,
            file_slots: self.slots,
        }
    }

    /// One reference per pointer of the durable generation, the copies of a
    /// shared slot spread out as a walk of many roots would give them.
    fn durable_refs(&self) -> Vec<Slot> {
        let most = self.durable.values().copied().max().unwrap_or(0);
        let mut refs = Vec::new();
        for round in 0..most {
            for (&slot, &count) in self.durable.iter().rev() {
                if count > round {
                    refs.push(Slot(slot));
                }
            }
        }
        refs
    }

    fn rebuild(&self) -> Space {
        Space::rebuild(
            Generation(self.generation),
            self.durable_slots,
            self.durable_refs(),
        )
        .expect("the durable state of the model is valid")
    }
}

/// Fails if `space` does not match the model in every way the public API
/// shows.
fn compare(model: &Model, space: &Space, at: &str) -> Result<(), String> {
    let mut diffs = Vec::new();
    if space.stats() != model.stats() {
        diffs.push(format!(
            "stats {:?}, model {:?}",
            space.stats(),
            model.stats()
        ));
    }
    if space.slot_count() != model.slots {
        diffs.push(format!("slot count {}", space.slot_count()));
    }
    if space.durable_generation() != Generation(model.generation) {
        diffs.push(format!("generation {:?}", space.durable_generation()));
    }
    if space.is_poisoned() != model.poisoned {
        diffs.push("poisoned".to_owned());
    }
    for s in 0..model.slots + 3 {
        let want = model.live.get(&s).copied().unwrap_or(0);
        if space.refs(Slot(s)) != want {
            diffs.push(format!(
                "slot {s}: {} refs, model {want}",
                space.refs(Slot(s))
            ));
        }
        let fresh = !model.poisoned && want > 0 && !model.durable.contains_key(&s);
        if space.can_overwrite(Slot(s)) != fresh {
            diffs.push(format!("slot {s}: can_overwrite is not {fresh}"));
        }
    }
    if diffs.is_empty() {
        Ok(())
    } else {
        Err(format!("{at}: {}", diffs.join("; ")))
    }
}

/// Fails unless the two hand out the same slots, in the same order.
fn same_allocs(a: &Space, b: &Space, at: &str) -> Result<(), String> {
    let (mut a, mut b) = (a.clone(), b.clone());
    for _ in 0..=a.stats().free {
        let (x, y) = (a.alloc(), b.alloc());
        if x != y {
            return Err(format!("{at}: rebuilt space allocates {y:?}, space {x:?}"));
        }
    }
    Ok(())
}

/// Checks one `alloc`: never a slot the durable generation reaches, never a
/// live slot, always the lowest free slot.
fn alloc(model: &mut Model, space: &mut Space, at: &str) -> Result<(), String> {
    let got = space.alloc();
    if model.poisoned {
        return if got == Err(SpaceError::Poisoned) {
            Ok(())
        } else {
            Err(format!("{at}: gave {got:?} while poisoned"))
        };
    }
    let slot = got.map_err(|e| format!("{at}: failed with {e}"))?.0;
    if model.durable.contains_key(&slot) {
        return Err(format!(
            "{at}: slot {slot} is reachable from the durable generation"
        ));
    }
    if model.live.contains_key(&slot) || slot < 2 {
        return Err(format!("{at}: slot {slot} is in use"));
    }
    let want = model.free().first().copied().unwrap_or(model.slots);
    if slot != want {
        return Err(format!("{at}: gave slot {slot}, lowest free is {want}"));
    }
    model.live.insert(slot, 1);
    model.slots = model.slots.max(slot + 1);
    Ok(())
}

/// Checks one successful commit, then that a `Space` rebuilt from the new
/// durable state is the same as the one under test.
fn commit(model: &mut Model, space: &mut Space, at: &str) -> Result<(), String> {
    let got = space.durable(Generation(model.generation + 1));
    if model.poisoned {
        return if got == Err(SpaceError::Poisoned) {
            Ok(())
        } else {
            Err(format!("{at}: gave {got:?} while poisoned"))
        };
    }
    got.map_err(|e| format!("{at}: failed with {e}"))?;
    model.generation += 1;
    model.durable = model.live.clone();
    model.durable_slots = model.slots;
    compare(model, space, at)?;
    let rebuilt = model.rebuild();
    compare(model, &rebuilt, &format!("{at}, rebuilt"))?;
    same_allocs(space, &rebuilt, at)
}

/// Runs `ops` against the model and a new `Space`, and returns the first
/// difference.
fn run(ops: &[Op]) -> Result<(), String> {
    let mut model = Model::new();
    let mut space = Space::new();
    for (n, op) in ops.iter().enumerate() {
        let at = format!("op {n} {op:?}");
        match *op {
            Op::Alloc => alloc(&mut model, &mut space, &at)?,
            Op::AddRef(p) => {
                let slot = model.slot(p);
                let want = model.check(slot);
                let got = space.add_ref(slot);
                if got != want {
                    return Err(format!("{at}: gave {got:?}, model {want:?}"));
                }
                if want.is_ok() {
                    *model.live.get_mut(&slot.0).expect("checked") += 1;
                }
            }
            Op::Release(p) => {
                let slot = model.slot(p);
                let want = model.check(slot);
                let got = space.release(slot);
                if got != want {
                    return Err(format!("{at}: gave {got:?}, model {want:?}"));
                }
                if want.is_ok() {
                    let count = model.live.get_mut(&slot.0).expect("checked");
                    *count -= 1;
                    if *count == 0 {
                        model.live.remove(&slot.0);
                    }
                }
            }
            Op::Durable => commit(&mut model, &mut space, &at)?,
            Op::DurableWrong(newer) => {
                let building = model.generation + 1;
                let g = Generation(if newer {
                    building + 1
                } else {
                    model.generation
                });
                let want = if model.poisoned {
                    SpaceError::Poisoned
                } else {
                    SpaceError::WrongGeneration {
                        expected: Generation(building),
                        got: g,
                    }
                };
                let got = space.durable(g);
                if got != Err(want) {
                    return Err(format!("{at}: gave {got:?}, want {want:?}"));
                }
            }
            Op::Abandon => {
                space.abandon();
                model.poisoned = true;
            }
            Op::Reopen => {
                space = model.rebuild();
                model.live = model.durable.clone();
                model.slots = model.durable_slots;
                model.poisoned = false;
            }
        }
        compare(&model, &space, &at)?;
    }
    Ok(())
}

proptest! {
    #[test]
    fn space_matches_model(ops in prop::collection::vec(op(), 1..128)) {
        if let Err(e) = run(&ops) {
            prop_assert!(false, "{}", e);
        }
    }
}

/// The three cases of the safety rule, in one fixed sequence the model
/// checks step by step.
#[test]
fn safety_rule_cases_in_model() {
    use Op::{Alloc, Durable, Release, Reopen};
    let ops = [
        Alloc,
        Alloc,
        Alloc,
        // Case 1: slot 4 was never durable, so it is free at once.
        Release(Pick::Any(4)),
        Alloc,
        Durable,
        // Case 2: slot 2 is reachable from generation 1, so it waits.
        Release(Pick::Any(2)),
        Alloc,
        Durable,
        Alloc,
        Durable,
        // Case 3: after reopen, slots only older generations reached are free.
        Release(Pick::Any(3)),
        Durable,
        Reopen,
        Alloc,
    ];
    run(&ops).unwrap();
}
