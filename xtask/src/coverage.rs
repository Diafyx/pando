//! The coverage gates for the Rust crates under `crates/`.
//!
//! Builds every crate with coverage turned on (cargo-llvm-cov), runs the
//! Rust tests, then builds the Python extension the same way and runs the
//! Python tests, so the Python bindings count too. Then it checks two gates:
//!
//! - Total line coverage of `crates/` is at least [`FLOOR`] percent.
//! - Every changed line that can run is covered. Changed means changed since
//!   the merge base of `COMPARE` (default `origin/main`), including changes
//!   not yet committed.
//!
//! The report is written to `target/coverage/lcov.info` (under
//! `CARGO_TARGET_DIR` when it is set), for editors and coverage viewers.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The lowest total line coverage allowed, in percent.
const FLOOR: f64 = 95.0;

/// Only files under this folder count. xtask is tooling and is not measured.
const MEASURED: &str = "crates/";

/// Line numbers of one file.
type Lines = BTreeSet<u32>;

/// Per file: the lines that can run, and those of them that ran.
#[derive(Debug, Default, PartialEq)]
struct FileCoverage {
    lines: Lines,
    covered: Lines,
}

pub fn run(root: &Path) -> Result<(), String> {
    let compare = env::var("COMPARE").unwrap_or_else(|_| "origin/main".to_owned());
    if crate::tool_missing(
        "cargo",
        &["llvm-cov", "--version"],
        "cargo install cargo-llvm-cov --locked, then rustup component add llvm-tools",
    )? || crate::uv_missing()?
    {
        return Ok(());
    }
    let lcov = measure(root)?;
    let report = parse_lcov(&lcov, root)?;
    let changed = changed_lines(root, &compare)?;
    let problems = check(&report, &changed);
    println!("{}", summary(&report));
    if problems.is_empty() {
        println!("Coverage gates passed.");
        return Ok(());
    }
    for problem in &problems {
        eprintln!("{problem}");
    }
    Err(format!("{} coverage gate(s) failed", problems.len()))
}

/// Runs the tests with coverage and returns the lcov report.
///
/// Everything builds in its own target folder, so the instrumented builds
/// never replace the normal ones. The Python tests use their own uv
/// environment there too, so the normal `.venv` keeps a normal build.
fn measure(root: &Path) -> Result<String, String> {
    let dir = coverage_dir(root);
    let report = dir.join("lcov.info");
    // maturin builds the wheel in a temporary folder; keep it in here too.
    let temp = dir.join("tmp");
    fs::create_dir_all(&temp).map_err(|e| format!("{}: {e}", temp.display()))?;
    let path = |sub: &str| dir.join(sub).to_string_lossy().into_owned();
    let mut envs: Vec<(String, String)> = vec![
        ("CARGO_TARGET_DIR".into(), path("target")),
        ("UV_PROJECT_ENVIRONMENT".into(), path("venv")),
        ("TMPDIR".into(), path("tmp")),
    ];
    let base: Vec<(&str, &str)> = pairs(&envs);
    let shown = crate::stdout(root, "cargo", &["llvm-cov", "show-env"], &base)?;
    envs.extend(parse_env(&shown)?);
    let envs = pairs(&envs);
    crate::cargo(root, &["llvm-cov", "clean", "--workspace"], &envs)?;
    crate::cargo(
        root,
        &[
            "test",
            "--workspace",
            "--exclude",
            "xtask",
            "--all-features",
            "--locked",
        ],
        &envs,
    )?;
    crate::run(
        root,
        "uv",
        &["sync", "--locked", "--no-install-project"],
        &envs,
    )?;
    crate::run(
        root,
        "uv",
        &["run", "--locked", "--no-sync", "maturin", "develop", "--uv"],
        &envs,
    )?;
    crate::run(
        root,
        "uv",
        &["run", "--locked", "--no-sync", "pytest"],
        &envs,
    )?;
    let output = report.to_string_lossy();
    crate::cargo(
        root,
        &["llvm-cov", "report", "--lcov", "--output-path", &output],
        &envs,
    )?;
    crate::read_text(&report)
}

/// `target/coverage`, under `CARGO_TARGET_DIR` when it is set.
fn coverage_dir(root: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), |dir| root.join(dir))
        .join("coverage")
}

fn pairs(envs: &[(String, String)]) -> Vec<(&str, &str)> {
    envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// Reads the `NAME=value` lines of `cargo llvm-cov show-env`. A value may be
/// in single quotes, with `'\''` for a quote inside it.
fn parse_env(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut envs = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (name, value) = line
            .split_once('=')
            .filter(|(name, _)| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
            .ok_or_else(|| format!("show-env: unexpected line `{line}`"))?;
        let value = match value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            Some(quoted) => quoted.replace("'\\''", "'"),
            None => value.to_owned(),
        };
        envs.push((name.to_owned(), value));
    }
    Ok(envs)
}

/// Reads an lcov report into per-file line sets, keyed by the path relative
/// to `root`. Files outside [`MEASURED`] are left out.
fn parse_lcov(text: &str, root: &Path) -> Result<BTreeMap<String, FileCoverage>, String> {
    let prefix = format!("{}/", root.display());
    let mut files = BTreeMap::new();
    let mut current: Option<(String, FileCoverage)> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            let path = path
                .strip_prefix(&prefix)
                .unwrap_or(path)
                .replace('\\', "/");
            current = Some((path, FileCoverage::default()));
        } else if let Some(data) = line.strip_prefix("DA:") {
            let (_, file) = current
                .as_mut()
                .ok_or_else(|| format!("lcov: `{line}` before any `SF:` line"))?;
            let mut fields = data.split(',');
            let (Some(number), Some(count)) = (fields.next(), fields.next()) else {
                return Err(format!("lcov: unexpected line `{line}`"));
            };
            let number: u32 = number
                .parse()
                .map_err(|_| format!("lcov: unexpected line `{line}`"))?;
            let count: u64 = count
                .parse()
                .map_err(|_| format!("lcov: unexpected line `{line}`"))?;
            file.lines.insert(number);
            if count > 0 {
                file.covered.insert(number);
            }
        } else if line == "end_of_record" {
            let (path, file) = current
                .take()
                .ok_or_else(|| "lcov: `end_of_record` before any `SF:` line".to_owned())?;
            if path.starts_with(MEASURED) {
                let entry: &mut FileCoverage = files.entry(path).or_default();
                entry.lines.extend(file.lines);
                entry.covered.extend(file.covered);
            }
        }
    }
    if current.is_some() {
        return Err("lcov: the last record has no `end_of_record`".to_owned());
    }
    Ok(files)
}

/// The added or changed lines of each file since the merge base of `compare`,
/// from `git diff --unified=0`. Every line of a file that git does not track
/// yet counts as changed.
fn changed_lines(root: &Path, compare: &str) -> Result<BTreeMap<String, Lines>, String> {
    let mut changed = tracked_changes(root, compare)?;
    let untracked = git(
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--",
            MEASURED,
        ],
    )?;
    for path in untracked.split('\0').filter(|path| !path.is_empty()) {
        let text = crate::read_text(&root.join(path))?;
        changed.insert(path.to_owned(), every_line(&text));
    }
    Ok(changed)
}

/// The line numbers `1..=n` of a text with `n` lines.
fn every_line(text: &str) -> Lines {
    (1..).zip(text.lines()).map(|(number, _)| number).collect()
}

fn tracked_changes(root: &Path, compare: &str) -> Result<BTreeMap<String, Lines>, String> {
    let base = git(root, &["merge-base", compare, "HEAD"])?;
    let diff = git(
        root,
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--unified=0",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            base.trim(),
            "--",
            MEASURED,
        ],
    )?;
    parse_diff(&diff)
}

/// Reads the `+++ b/<path>` and `@@ -a,b +c,d @@` lines of a diff with no
/// context lines.
fn parse_diff(text: &str) -> Result<BTreeMap<String, Lines>, String> {
    let mut files: BTreeMap<String, Lines> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            current = match path {
                "/dev/null" => None,
                _ => Some(
                    path.strip_prefix("b/")
                        .ok_or_else(|| format!("diff: unexpected path line `{line}`"))?
                        .to_owned(),
                ),
            };
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            let Some(path) = &current else { continue };
            let new = hunk
                .split(' ')
                .find_map(|part| part.strip_prefix('+'))
                .ok_or_else(|| format!("diff: unexpected hunk line `{line}`"))?;
            let (start, count) = new.split_once(',').unwrap_or((new, "1"));
            let error = || format!("diff: unexpected hunk line `{line}`");
            let start: u32 = start.parse().map_err(|_| error())?;
            let count: u32 = count.parse().map_err(|_| error())?;
            files
                .entry(path.clone())
                .or_default()
                .extend(start..start + count);
        }
    }
    Ok(files)
}

/// Both gates. Returns one message per failure.
fn check(
    report: &BTreeMap<String, FileCoverage>,
    changed: &BTreeMap<String, Lines>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let (covered, total) = totals(report);
    if let Some(percent) = percent(covered, total)
        && percent < FLOOR
    {
        problems.push(format!(
            "Total line coverage is {percent:.2}% ({covered} of {total} lines), below the {FLOOR}% floor."
        ));
    }
    for (path, lines) in changed {
        let Some(file) = report.get(path) else {
            continue;
        };
        let missed: Vec<u32> = lines
            .iter()
            .copied()
            .filter(|line| file.lines.contains(line) && !file.covered.contains(line))
            .collect();
        if !missed.is_empty() {
            problems.push(format!(
                "{path}: changed lines not covered by any test: {}",
                ranges(&missed)
            ));
        }
    }
    problems
}

fn totals(report: &BTreeMap<String, FileCoverage>) -> (usize, usize) {
    report.values().fold((0, 0), |(covered, total), file| {
        (covered + file.covered.len(), total + file.lines.len())
    })
}

/// The percentage, or `None` when there are no lines to measure.
#[expect(clippy::cast_precision_loss, reason = "line counts are far below 2^52")]
fn percent(covered: usize, total: usize) -> Option<f64> {
    (total > 0).then_some(covered as f64 * 100.0 / total as f64)
}

fn summary(report: &BTreeMap<String, FileCoverage>) -> String {
    let (covered, total) = totals(report);
    match percent(covered, total) {
        Some(percent) => format!(
            "Line coverage of {MEASURED}: {percent:.2}% ({covered} of {total} lines, floor {FLOOR}%)"
        ),
        None => format!("Line coverage of {MEASURED}: no lines to measure yet"),
    }
}

/// Formats sorted line numbers as ranges, such as `3-5, 9`.
fn ranges(lines: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut iter = lines.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.next_if(|&next| next == end + 1).is_some() {
            end += 1;
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    parts.join(", ")
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::output(root, "git", args, None)?;
    if !output.status.success() {
        return Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| format!("`git {}` printed non-UTF-8", args.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(numbers: &[u32]) -> Lines {
        numbers.iter().copied().collect()
    }

    fn file(all: &[u32], covered: &[u32]) -> FileCoverage {
        FileCoverage {
            lines: lines(all),
            covered: lines(covered),
        }
    }

    #[test]
    fn reads_lcov_and_keeps_only_measured_files() {
        let text = "\
SF:/repo/crates/pando-db/src/lib.rs
FN:3,f
DA:3,2
DA:4,0
DA:5,1,abc
end_of_record
SF:/repo/xtask/src/main.rs
DA:1,0
end_of_record
SF:/repo/crates/pando-db/src/lib.rs
DA:4,7
end_of_record
";
        let report = parse_lcov(text, Path::new("/repo")).unwrap();
        assert_eq!(
            report,
            BTreeMap::from([(
                "crates/pando-db/src/lib.rs".to_owned(),
                file(&[3, 4, 5], &[3, 4, 5])
            )])
        );
    }

    #[test]
    fn rejects_broken_lcov() {
        for bad in [
            "DA:1,1\n",
            "SF:a\nDA:x,1\nend_of_record\n",
            "SF:a\nDA:1\n",
            "end_of_record\n",
        ] {
            assert!(
                parse_lcov(bad, Path::new("/repo")).is_err(),
                "accepted: {bad:?}"
            );
        }
    }

    #[test]
    fn reads_added_lines_from_a_diff() {
        let text = "\
diff --git a/crates/a.rs b/crates/a.rs
--- a/crates/a.rs
+++ b/crates/a.rs
@@ -1,0 +2,3 @@ fn x() {
+a
+b
+c
@@ -9 +12 @@
-old
+new
@@ -20,2 +23,0 @@
-gone
-gone
diff --git a/crates/b.rs b/crates/b.rs
--- a/crates/b.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-x
-y
";
        assert_eq!(
            parse_diff(text).unwrap(),
            BTreeMap::from([("crates/a.rs".to_owned(), lines(&[2, 3, 4, 12]))])
        );
        assert!(parse_diff("+++ c/x.rs\n").is_err());
        assert!(parse_diff("+++ b/x.rs\n@@ -1 +x @@\n").is_err());
    }

    #[test]
    fn floor_and_changed_lines() {
        let report = BTreeMap::from([
            ("crates/a.rs".to_owned(), file(&[1, 2, 3, 4], &[1, 2, 3])),
            ("crates/b.rs".to_owned(), file(&[1], &[1])),
        ]);
        // 4 of 5 lines: below the floor. Line 9 cannot run; line 4 is missed.
        let changed = BTreeMap::from([
            ("crates/a.rs".to_owned(), lines(&[1, 4, 9])),
            ("crates/new.txt".to_owned(), lines(&[1])),
        ]);
        let problems = check(&report, &changed);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("Total line coverage is 80.00% (4 of 5 lines)"));
        assert_eq!(
            problems[1],
            "crates/a.rs: changed lines not covered by any test: 4"
        );
        // Changed lines that all ran, and no code at all, both pass.
        let full = BTreeMap::from([("crates/b.rs".to_owned(), file(&[1], &[1]))]);
        assert_eq!(check(&full, &changed), Vec::<String>::new());
        assert_eq!(check(&BTreeMap::new(), &changed), Vec::<String>::new());
    }

    #[test]
    fn new_files_count_every_line() {
        assert_eq!(every_line("a\nb\n\nc"), lines(&[1, 2, 3, 4]));
        assert_eq!(every_line(""), lines(&[]));
    }

    #[test]
    fn formats_line_ranges() {
        assert_eq!(ranges(&[3, 4, 5, 9, 11, 12]), "3-5, 9, 11-12");
        assert_eq!(ranges(&[]), "");
    }

    #[test]
    fn reads_show_env_output() {
        let text = "A=1\nB='/a b/%p'\nC='it'\\''s'\n\n";
        assert_eq!(
            parse_env(text).unwrap(),
            vec![
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "/a b/%p".to_owned()),
                ("C".to_owned(), "it's".to_owned()),
            ]
        );
        assert!(parse_env("not a variable\n").is_err());
        assert!(parse_env("=x\n").is_err());
    }
}
