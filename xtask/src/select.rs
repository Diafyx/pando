//! Picks the CI jobs to run, and the skips that `ci-gate` accepts.
//!
//! The `changes` job in `.github/workflows/ci.yml` runs this with:
//!
//! - `GITHUB_EVENT_NAME`: set by GitHub Actions.
//! - `CHANGED_GROUPS`: the `changes` output of dorny/paths-filter, a JSON list
//!   of the groups in `.github/filters.yml` that the changed files match.
//! - `PR_LABELS`: a JSON list of the pull request's labels.
//! - `CI_FULL`: `true` when another workflow calls CI with input `full`, as
//!   the release workflow does. It runs every job, like the `ci:full` label.
//!
//! It writes `<job>=true|false` lines, `allowed-skips=<jobs>` and
//! `bench-accept=true|false` to the file in `GITHUB_OUTPUT`, and to standard
//! output.

use std::env;
use std::path::Path;

/// Every group in `.github/filters.yml`. The filter guard checks that the
/// file has exactly these.
pub const GROUPS: &[&str] = &["ci", "build", "rust", "python", "docs", "repo"];

/// Shared inputs: a change to one of these groups runs every job.
const SHARED: &[&str] = &["ci", "build"];

/// The groups that select each job, besides the shared ones. The `lint` job
/// always runs, so it is not listed. Python builds the Rust crates, so a Rust
/// change runs the Python job too. Coverage counts the Python tests, so a
/// Python change runs it too.
const JOBS: &[(&str, &[&str])] = &[
    ("rust", &["rust"]),
    ("python", &["rust", "python"]),
    ("coverage", &["rust", "python"]),
    ("semver", &["rust"]),
    ("sim", &["rust"]),
    ("bench", &["rust"]),
];

/// Jobs that run on every pull request and on no other event.
const PR_ONLY: &[&str] = &["pr-size"];

/// A pull request with this label runs every job.
const FULL_LABEL: &str = "ci:full";

/// A pull request with this label passes the bench job even when a benchmark
/// got slower than the limit. The job still runs and reports.
const BENCH_ACCEPT_LABEL: &str = "bench:accept";

/// Reads the inputs from the environment and writes the outputs.
pub fn run(_root: &Path) -> Result<(), String> {
    let event = env::var("GITHUB_EVENT_NAME")
        .map_err(|_| "GITHUB_EVENT_NAME is not set. This command is for CI.".to_owned())?;
    let groups = parse_list(&env::var("CHANGED_GROUPS").unwrap_or_default())
        .map_err(|e| format!("CHANGED_GROUPS: {e}"))?;
    let labels = parse_list(&env::var("PR_LABELS").unwrap_or_default())
        .map_err(|e| format!("PR_LABELS: {e}"))?;
    let full = env::var("CI_FULL").is_ok_and(|value| value == "true");
    let text = render(&select(&event, &groups, &labels, full)?) + &bench_accept(&labels);
    print!("{text}");
    crate::append_env_file("GITHUB_OUTPUT", &text)
}

/// Returns, for every job in [`JOBS`] and [`PR_ONLY`], whether it runs.
/// With `full`, every job in [`JOBS`] runs.
fn select(
    event: &str,
    groups: &[String],
    labels: &[String],
    full: bool,
) -> Result<Vec<(&'static str, bool)>, String> {
    if let Some(unknown) = groups.iter().find(|g| !GROUPS.contains(&g.as_str())) {
        return Err(format!("unknown filter group `{unknown}`"));
    }
    let hit = |names: &[&str]| groups.iter().any(|g| names.contains(&g.as_str()));
    let is_pr = event == "pull_request";
    let run_all = full || !is_pr || labels.iter().any(|l| l == FULL_LABEL) || hit(SHARED);
    Ok(JOBS
        .iter()
        .map(|&(job, trigger)| (job, run_all || hit(trigger)))
        .chain(PR_ONLY.iter().map(|&job| (job, is_pr)))
        .collect())
}

/// Formats the selection as step outputs. A job that does not run is an
/// allowed skip for `ci-gate`; every other job must succeed.
fn render(selected: &[(&str, bool)]) -> String {
    let skips: Vec<&str> = selected
        .iter()
        .filter(|(_, runs)| !runs)
        .map(|(job, _)| *job)
        .collect();
    selected
        .iter()
        .map(|(job, runs)| format!("{job}={runs}\n"))
        .chain([format!("allowed-skips={}\n", skips.join(","))])
        .collect()
}

/// The `bench-accept` output: whether the pull request has the
/// [`BENCH_ACCEPT_LABEL`] label.
fn bench_accept(labels: &[String]) -> String {
    let accept = labels.iter().any(|l| l == BENCH_ACCEPT_LABEL);
    format!("bench-accept={accept}\n")
}

/// Parses a JSON list of strings, such as `["rust","docs"]`. An empty or
/// blank input is an empty list. Strings may use the escapes `\"`, `\\` and
/// `\/`; any other escape is an error.
fn parse_list(text: &str) -> Result<Vec<String>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let error = || format!("expected a JSON list of strings, got {text}");
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(error)?;
    let mut items = Vec::new();
    let mut chars = inner.trim().chars().peekable();
    while chars.peek().is_some() {
        if chars.next() != Some('"') {
            return Err(error());
        }
        let mut item = String::new();
        loop {
            match chars.next().ok_or_else(error)? {
                '"' => break,
                '\\' => match chars.next() {
                    Some(c @ ('"' | '\\' | '/')) => item.push(c),
                    _ => return Err(format!("unsupported escape in {text}")),
                },
                c => item.push(c),
            }
        }
        items.push(item);
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        match chars.next() {
            None => break,
            Some(',') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
            Some(_) => return Err(error()),
        }
        if chars.peek().is_none() {
            return Err(error());
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|&item| item.to_owned()).collect()
    }

    fn jobs(event: &str, groups: &[&str], labels: &[&str]) -> Vec<(&'static str, bool)> {
        select(event, &list(groups), &list(labels), false).unwrap()
    }

    #[test]
    fn pull_requests_run_the_jobs_of_their_groups() {
        let pr = |groups| jobs("pull_request", groups, &[]);
        let job = |rust, python, semver| {
            [
                ("rust", rust),
                ("python", python),
                ("coverage", python),
                ("semver", semver),
                ("sim", semver),
                ("bench", semver),
                ("pr-size", true),
            ]
        };
        let both = job(true, true, true);
        let python = job(false, true, false);
        let neither = job(false, false, false);
        assert_eq!(pr(&["rust"]), both);
        assert_eq!(pr(&["python"]), python);
        assert_eq!(pr(&["docs", "repo"]), neither);
        assert_eq!(pr(&[]), neither);
    }

    #[test]
    fn shared_groups_full_label_and_other_events_run_everything() {
        let all = [
            ("rust", true),
            ("python", true),
            ("coverage", true),
            ("semver", true),
            ("sim", true),
            ("bench", true),
            ("pr-size", true),
        ];
        assert_eq!(jobs("pull_request", &["ci"], &[]), all);
        assert_eq!(jobs("pull_request", &["build", "docs"], &[]), all);
        assert_eq!(jobs("pull_request", &["docs"], &["size/S", "ci:full"]), all);
        // pr-size needs a pull request, so other events skip it.
        let no_pr = [
            ("rust", true),
            ("python", true),
            ("coverage", true),
            ("semver", true),
            ("sim", true),
            ("bench", true),
            ("pr-size", false),
        ];
        assert_eq!(jobs("push", &[], &[]), no_pr);
        assert_eq!(jobs("workflow_dispatch", &[], &[]), no_pr);
        // A call with `full` from a workflow that a pull request started.
        let called = select("pull_request", &list(&["docs"]), &[], true).unwrap();
        assert_eq!(called, all);
    }

    #[test]
    fn unknown_groups_are_an_error() {
        assert!(select("pull_request", &list(&["rusty"]), &[], false).is_err());
    }

    #[test]
    fn renders_outputs_and_allowed_skips() {
        assert_eq!(
            render(&[("rust", false), ("python", true)]),
            "rust=false\npython=true\nallowed-skips=rust\n"
        );
        assert_eq!(
            render(&[("rust", true), ("python", true)]),
            "rust=true\npython=true\nallowed-skips=\n"
        );
    }

    #[test]
    fn bench_accept_follows_its_label() {
        assert_eq!(
            bench_accept(&list(&["bench:accept"])),
            "bench-accept=true\n"
        );
        assert_eq!(bench_accept(&list(&["ci:full"])), "bench-accept=false\n");
        assert_eq!(bench_accept(&[]), "bench-accept=false\n");
    }

    #[test]
    fn parses_json_string_lists() {
        assert_eq!(parse_list("").unwrap(), list(&[]));
        assert_eq!(parse_list("[]").unwrap(), list(&[]));
        assert_eq!(
            parse_list(" [ \"rust\" , \"docs\" ] ").unwrap(),
            list(&["rust", "docs"])
        );
        assert_eq!(
            parse_list(r#"["good first issue","a\"b\\c\/d"]"#).unwrap(),
            list(&["good first issue", "a\"b\\c/d"])
        );
        for bad in [
            "rust",
            "[rust]",
            "[\"a\",]",
            "[\"a\" \"b\"]",
            "[\"a",
            r#"["\n"]"#,
            "{}",
        ] {
            assert!(parse_list(bad).is_err(), "accepted: {bad}");
        }
    }
}
