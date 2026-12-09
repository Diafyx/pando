//! The `pando-sim` command line.

use std::process::Command;

use pando_sim::cli;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|arg| (*arg).to_owned()).collect()
}

#[test]
fn runs_seeds_and_replays_one() {
    let report = cli(&args(&["--seeds", "20"])).unwrap();
    assert!(
        report.starts_with("careful: 20 seed(s) from 0 passed, digest 0x"),
        "{report}"
    );
    let report = cli(&args(&["--seed", "7", "--store", "careful"])).unwrap();
    assert!(
        report.starts_with("careful: 1 seed(s) from 7 passed"),
        "{report}"
    );
}

#[test]
fn start_moves_the_seeds() {
    let report = cli(&args(&["--start", "1000", "--seeds", "3"])).unwrap();
    assert!(
        report.starts_with("careful: 3 seed(s) from 1000 passed"),
        "{report}"
    );
    let last = u64::MAX.to_string();
    let report = cli(&args(&["--seed", &last])).unwrap();
    assert!(
        report.starts_with(&format!("careful: 1 seed(s) from {last} passed")),
        "{report}"
    );
    let error = cli(&args(&["--start", &last, "--seeds", "2"])).unwrap_err();
    assert_eq!(
        error,
        format!("2 seeds from {last} go past the last seed, {last}")
    );
}

#[test]
fn a_failure_says_how_to_replay() {
    let failure = cli(&args(&["--store", "careless", "--seed", "2"])).unwrap_err();
    assert!(failure.starts_with("seed 2, step "), "{failure}");
    assert!(
        failure.ends_with("Replay with: cargo xtask sim --store careless --seed 2"),
        "{failure}"
    );
}

#[test]
fn self_test_finds_the_careless_store() {
    let report = cli(&args(&["--self-test"])).unwrap();
    assert!(
        report.starts_with("self-test passed: the careless store fails on seed 0"),
        "{report}"
    );
}

#[test]
fn rejects_bad_arguments() {
    for (bad, message) in [
        (&["--seeds"][..], "--seeds needs a value"),
        (&["--seed", "x"], "--seed: `x` is not a whole number"),
        (&["--store", "nope"], "unknown store `nope`"),
        (&["--fast"], "unknown argument `--fast`"),
    ] {
        let error = cli(&args(bad)).unwrap_err();
        assert!(error.starts_with(message), "{error}");
    }
}

#[test]
fn the_binary_reports_and_exits() {
    let bin = env!("CARGO_BIN_EXE_pando-sim");
    let ok = Command::new(bin).args(["--seeds", "3"]).output().unwrap();
    assert!(ok.status.success());
    assert!(String::from_utf8_lossy(&ok.stdout).starts_with("careful: 3 seed(s)"));
    let bad = Command::new(bin).arg("--fast").output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).starts_with("unknown argument"));
}
