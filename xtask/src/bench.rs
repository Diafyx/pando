//! `cargo xtask bench`: the benchmarks in `crates/pando-bench` and the
//! regression gate.
//!
//! Gungraun runs each benchmark once under Valgrind and counts the CPU
//! instructions it runs, so the same code gives the same count every time.
//! The gate unpacks the merge base of `COMPARE` (default `origin/main`) into
//! a separate folder and runs its benchmarks. Then it runs the benchmarks of
//! the working tree, including changes not yet committed, and fails if one of
//! them runs more than [`LIMIT`] more instructions than on the base, unless
//! `BENCH_ACCEPT` is `true` (the `bench:accept` label in CI).
//!
//! The base builds into its own target folder. Cargo decides whether to
//! rebuild from file times, so two source folders sharing one target folder
//! could reuse each other's builds and compare the base with itself. The
//! benchmarks use relative paths, so the folders' locations do not change
//! the counts. The report is printed and, in CI, added to the job summary.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The largest allowed increase in instructions, per benchmark.
const LIMIT: &str = "2%";

/// Gungraun's exit code when a benchmark is over its limit.
const REGRESSED: i32 = 3;

/// The name the base run saves its counts under.
const BASELINE: &str = "base";

/// Where the base keeps its benchmarks. Without them there is nothing to
/// compare with, for example before this gate was added.
const BENCHES: &str = "crates/pando-bench/benches";

pub fn run(root: &Path) -> Result<(), String> {
    if crate::tool_missing(
        "valgrind",
        &["--version"],
        "your package manager, for example: sudo apt-get install valgrind",
    )? || crate::tool_missing(
        "gungraun-runner",
        &["--version"],
        "cargo install gungraun-runner --locked --version <the gungraun version in crates/pando-bench/Cargo.toml>",
    )? {
        return Ok(());
    }
    let compare = env::var("COMPARE").unwrap_or_else(|_| "origin/main".to_owned());
    let target = target_dir(root);
    // Deleted on every run: the base files, and the saved counts, so an old
    // baseline is never compared with.
    let dir = target.join("bench");
    // Kept between runs, so the base does not rebuild its dependencies.
    let base_target = target.join("bench-base");
    let home = dir.join("gungraun");
    let base = crate::stdout(root, "git", &["merge-base", &compare, "HEAD"], &[])?
        .trim()
        .to_owned();
    let base_root = unpack(root, &base, &dir)?;

    let (code, report) = if base_root.join(BENCHES).is_dir() {
        let save = format!("--save-baseline={BASELINE}");
        bench(&base_root, &base_target, &home, &[&save])?;
        let compare_with = format!("--baseline={BASELINE}");
        let limit = format!("--callgrind-limits=ir={LIMIT}");
        bench(root, &target, &home, &[&compare_with, &limit])?
    } else {
        println!("The base has no benchmarks, so this run has nothing to compare with.");
        bench(root, &target, &home, &[])?
    };
    let accept = env::var("BENCH_ACCEPT").is_ok_and(|v| v == "true");
    print!("{report}");
    let text = summary(&compare, &base, &report, accept);
    crate::append_env_file("GITHUB_STEP_SUMMARY", &text)?;
    verdict(code, accept)
}

/// `target`, or `CARGO_TARGET_DIR` when it is set, as an absolute path.
pub(crate) fn target_dir(root: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), |dir| root.join(dir))
}

/// Unpacks the files of commit `base` into `dir/base`, after deleting
/// everything in `dir`, and returns that folder.
fn unpack(root: &Path, base: &str, dir: &Path) -> Result<PathBuf, String> {
    let base_root = dir.join("base");
    let archive = dir.join("base.tar");
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(|e| format!("could not delete {}: {e}", dir.display()))?;
    }
    fs::create_dir_all(&base_root)
        .map_err(|e| format!("could not create {}: {e}", base_root.display()))?;
    let archive_arg = archive.to_string_lossy();
    crate::run(
        root,
        "git",
        &["archive", "--format=tar", "--output", &archive_arg, base],
        &[],
    )?;
    // `-m` gives the files the current time instead of the commit time, so
    // cargo always sees them as newer than an earlier build of another base.
    crate::run(&base_root, "tar", &["-xmf", &archive_arg], &[])?;
    Ok(base_root)
}

/// Runs the benchmarks of the workspace in `root`, built in `target`, with
/// extra Gungraun options. Returns Gungraun's exit code and its report.
fn bench(
    root: &Path,
    target: &Path,
    home: &Path,
    options: &[&str],
) -> Result<(Option<i32>, String), String> {
    // A folder left by an interrupted run would change what the setup code
    // does, and with it the heap state the measured code starts in.
    let files = target.join("tmp").join("bench");
    if files.exists() {
        fs::remove_dir_all(&files)
            .map_err(|e| format!("could not delete {}: {e}", files.display()))?;
    }
    let program = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut args = vec![
        "bench",
        "--locked",
        "--package",
        "pando-bench",
        "--",
        "--callgrind-metrics=ir",
    ];
    args.extend_from_slice(options);
    println!("$ cargo {} (in {})", args.join(" "), root.display());
    let output = Command::new(program)
        .args(&args)
        .env("CARGO_TARGET_DIR", target)
        .env("GUNGRAUN_HOME", home)
        .env("GUNGRAUN_COLOR", "never")
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("could not start `cargo bench`: {e}"))?;
    let report = String::from_utf8_lossy(&output.stdout).into_owned();
    Ok((output.status.code(), report))
}

/// The job summary: what the run compared with, and Gungraun's report.
fn summary(compare: &str, base: &str, report: &str, accept: bool) -> String {
    let short = base.get(..12).unwrap_or(base);
    let rule = if accept {
        "The `bench:accept` label is set, so a slowdown does not fail the gate.".to_owned()
    } else {
        format!("A benchmark fails the gate when it runs more than {LIMIT} more instructions.")
    };
    format!(
        "## Benchmarks\n\n\
         Instructions per benchmark, compared with `{short}` (the merge base \
         with `{compare}`). {rule}\n\n```text\n{}\n```\n",
        report.trim_end()
    )
}

/// Turns Gungraun's exit code into the result of the gate. With `accept`, a
/// slowdown passes with a note.
fn verdict(code: Option<i32>, accept: bool) -> Result<(), String> {
    match code {
        Some(0) => Ok(()),
        Some(REGRESSED) if accept => {
            println!("A benchmark got slower than the limit, accepted by the bench:accept label.");
            Ok(())
        }
        Some(REGRESSED) => Err(format!(
            "a benchmark runs more than {LIMIT} more instructions than on the base (see the report above)"
        )),
        Some(code) => Err(format!("`cargo bench` failed (exit code {code})")),
        None => Err("`cargo bench` was stopped by a signal".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_names_the_regression() {
        assert_eq!(verdict(Some(0), false), Ok(()));
        assert!(
            verdict(Some(REGRESSED), false)
                .unwrap_err()
                .contains("more than 2%")
        );
        assert_eq!(
            verdict(Some(101), false),
            Err("`cargo bench` failed (exit code 101)".to_owned())
        );
        assert!(verdict(None, false).unwrap_err().contains("signal"));
    }

    #[test]
    fn the_label_accepts_only_a_slowdown() {
        assert_eq!(verdict(Some(REGRESSED), true), Ok(()));
        assert!(verdict(Some(101), true).is_err());
        assert!(verdict(None, true).is_err());
    }

    #[test]
    fn summary_shows_the_base_and_the_report() {
        let text = summary("origin/main", "0123456789abcdef", "a\nb\n\n", false);
        assert!(text.starts_with("## Benchmarks\n"));
        assert!(text.contains("compared with `0123456789ab` (the merge base with `origin/main`)"));
        assert!(text.contains("more than 2% more instructions"));
        assert!(text.ends_with("```text\na\nb\n```\n"));
        // A short or odd base is shown as it is.
        assert!(summary("x", "abc", "", false).contains("`abc`"));
        assert!(summary("x", "abc", "", true).contains("`bench:accept` label is set"));
    }
}
