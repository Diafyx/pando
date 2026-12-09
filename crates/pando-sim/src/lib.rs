//! Deterministic simulation tests for pando.
//!
//! A simulation runs code against a [`SimDisk`] that injects IO errors,
//! lost syncs, crashes and torn writes, all chosen by one seed. The same
//! seed always makes the same choices, on every platform, so a failure
//! replays exactly with `cargo xtask sim --seed <seed>`.
//!
//! For now the code under test is a toy store ([`toy`]). The storage
//! engine joins it in milestone v0.1.0.

pub mod disk;
pub mod rng;
pub mod toy;

pub use disk::{Faults, SimDisk};
pub use rng::Rng;

use toy::Store;

/// Save steps in one simulation.
const STEPS: u64 = 200;

/// Attempts at recovery before the run fails. Recovery only reads, so
/// injected IO errors are retried, as a real program would.
const RECOVER_ATTEMPTS: u32 = 100;

/// Runs one simulation of store `S` with `seed`.
///
/// The run saves random numbers. Before some saves it arms a crash a few
/// operations ahead, and between saves it sometimes crashes the disk. After
/// every crash or failed save it recovers and checks that the store holds
/// the last number saved without error, or the number whose save failed
/// (which may or may not have reached the disk).
///
/// Returns a digest of the final disk, to compare runs.
///
/// # Errors
///
/// A message with the seed and the step when the check fails.
pub fn run<S: Store>(seed: u64) -> Result<u64, String> {
    let mut rng = Rng::new(seed);
    let faults = Faults::random(&mut rng);
    let disk = SimDisk::new(rng.fork(), faults);
    let fail = |step: u64, what: String| format!("seed {seed}, step {step}: {what}");
    let mut store: S = recover(&disk).map_err(|what| fail(0, what))?;
    let mut saved = store.value();
    for step in 1..=STEPS {
        if rng.chance(100) {
            disk.arm_crash(rng.below(4) + 1);
        }
        let value = rng.next_u64() | 1;
        let saved_ok = store.save(value).is_ok();
        disk.disarm_crash();
        let crashed = if saved_ok {
            saved = value;
            if !rng.chance(50) {
                continue;
            }
            disk.crash();
            None
        } else {
            disk.crash();
            Some(value)
        };
        store = recover(&disk).map_err(|what| fail(step, what))?;
        let found = store.value();
        if found != saved && Some(found) != crashed {
            let expected = match crashed {
                Some(attempt) => format!("{saved:#018x} or {attempt:#018x}"),
                None => format!("{saved:#018x}"),
            };
            return Err(fail(
                step,
                format!("recovered {found:#018x}, expected {expected} (faults: {faults:?})"),
            ));
        }
        saved = found;
    }
    Ok(disk.digest())
}

fn recover<S: Store>(disk: &SimDisk) -> Result<S, String> {
    let mut error = String::new();
    for _ in 0..RECOVER_ATTEMPTS {
        match S::recover(disk) {
            Ok(store) => return Ok(store),
            Err(e) => error = e.to_string(),
        }
    }
    Err(format!(
        "recovery failed {RECOVER_ATTEMPTS} times, last error: {error}"
    ))
}

/// The stores the command line can run.
const STORES: &[&str] = &["careful", "careless"];

/// Seeds the self-test tries before it gives up.
const SELF_TEST_SEEDS: u64 = 1000;

/// The `pando-sim` command line. Returns the report to print, or the
/// failure.
///
/// - `--seeds N`: run `N` seeds (default 1000).
/// - `--start N`: start at seed `N` (default 0), so a long run can test
///   seeds that earlier runs did not.
/// - `--seed N`: run only seed `N`, to replay a failure.
/// - `--store careful|careless`: the store to test (default `careful`).
/// - `--self-test`: check that the harness catches the careless store and
///   that the seed it fails on replays the same way.
///
/// # Errors
///
/// A usage error, or the failure of a seed with how to replay it.
pub fn cli(args: &[String]) -> Result<String, String> {
    let (mut start, mut count) = (0, 1000);
    let mut store = STORES[0];
    let mut self_test = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |text: &str| {
            text.parse::<u64>()
                .map_err(|_| format!("{arg}: `{text}` is not a whole number"))
        };
        match arg {
            "--seeds" => count = number(value()?)?,
            "--start" => start = number(value()?)?,
            "--seed" => (start, count) = (number(value()?)?, 1),
            "--store" => {
                let name = value()?;
                store = STORES.iter().find(|s| **s == name).ok_or(format!(
                    "unknown store `{name}`; stores: {}",
                    STORES.join(", ")
                ))?;
            }
            "--self-test" => self_test = true,
            _ => {
                return Err(format!(
                    "unknown argument `{arg}`. Usage: pando-sim [--seeds N] [--start N] [--seed N] \
                     [--store {}] [--self-test]",
                    STORES.join("|")
                ));
            }
        }
    }
    if self_test {
        return self_check();
    }
    let run_one = if store == "careless" {
        run::<toy::Careless>
    } else {
        run::<toy::Careful>
    };
    if start.checked_add(count.saturating_sub(1)).is_none() {
        return Err(format!(
            "{count} seeds from {start} go past the last seed, {}",
            u64::MAX
        ));
    }
    let mut digest = disk::Fnv::new();
    for seed in (0..count).map(|i| start + i) {
        let result = run_one(seed).map_err(|failure| {
            format!("{failure}\nReplay with: cargo xtask sim --store {store} --seed {seed}")
        })?;
        digest.add(&result.to_le_bytes());
    }
    Ok(format!(
        "{store}: {count} seed(s) from {start} passed, digest {:#018x}",
        digest.finish()
    ))
}

/// Checks that the harness catches the careless store, and that the seed it
/// fails on gives the same failure again.
fn self_check() -> Result<String, String> {
    self_check_with(run::<toy::Careless>)
}

fn self_check_with(run: impl Fn(u64) -> Result<u64, String>) -> Result<String, String> {
    let (seed, failure) = (0..SELF_TEST_SEEDS)
        .find_map(|seed| run(seed).err().map(|failure| (seed, failure)))
        .ok_or(format!(
            "self-test failed: the careless store passed {SELF_TEST_SEEDS} seeds"
        ))?;
    let again = run(seed);
    if again.as_ref().err() != Some(&failure) {
        return Err(format!(
            "self-test failed: seed {seed} gave `{failure}`, then {again:?}"
        ));
    }
    Ok(format!(
        "self-test passed: the careless store fails on seed {seed}, and the seed replays:
{failure}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn self_test_fails_if_nothing_is_caught_or_a_seed_does_not_replay() {
        let caught_nothing = self_check_with(Ok).unwrap_err();
        assert_eq!(
            caught_nothing,
            "self-test failed: the careless store passed 1000 seeds"
        );
        let calls = Cell::new(0);
        let flaky = |_| {
            calls.set(calls.get() + 1);
            Err(format!("failure {}", calls.get()))
        };
        assert_eq!(
            self_check_with(flaky).unwrap_err(),
            "self-test failed: seed 0 gave `failure 1`, then Err(\"failure 2\")"
        );
    }
}
