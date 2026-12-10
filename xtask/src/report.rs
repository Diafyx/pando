//! `cargo xtask ci-failure`: reports a failed scheduled workflow (nightly or
//! canary) in one tracking issue.
//!
//! Each workflow has one open issue at most, titled `<Workflow> failed` and
//! labelled [`LABEL`]. The first failure opens it; later failures add a
//! comment, so a failure that lasts for days does not open an issue a day.
//! Close the issue after the fix; the next failure opens a new one.
//!
//! Environment:
//!
//! - `WORKFLOW`: the workflow name, such as `Nightly`.
//! - `RESULTS`: the jobs and their results, such as `sim=success mutants=failure`.
//! - `RUN_URL`: the link to the run.
//! - `GITHUB_SHA`: the commit the run tested.
//! - `DRY_RUN`: `true` prints what it would post instead of posting.

use std::env;
use std::path::Path;

/// The label of the tracking issues.
pub(crate) const LABEL: &str = "ci:failure";

pub(crate) fn run(root: &Path) -> Result<(), String> {
    let var = |name: &str| {
        env::var(name).map_err(|_| format!("{name} is not set. This command is for CI."))
    };
    let workflow = var("WORKFLOW")?;
    let results = var("RESULTS")?;
    let run_url = var("RUN_URL")?;
    let sha = var("GITHUB_SHA")?;
    let dry_run = env::var("DRY_RUN").is_ok_and(|v| v == "true");

    let failed = failed_jobs(&results)?;
    if failed.is_empty() && !dry_run {
        println!("Every job passed; nothing to report.");
        return Ok(());
    }
    let title = format!("{workflow} failed");
    let details = details(&failed, &run_url, &sha);
    let listed = crate::stdout(
        root,
        "gh",
        &[
            "issue",
            "list",
            "--state",
            "open",
            "--label",
            LABEL,
            "--json",
            "number,title",
            "--jq",
            r#".[] | "\(.number) \(.title)""#,
        ],
        &[],
    )?;
    let (args, body) = match open_issue(&listed, &title) {
        Some(number) => (
            vec!["issue".to_owned(), "comment".to_owned(), number.to_string()],
            format!("Failed again.\n\n{details}"),
        ),
        None => (
            ["issue", "create", "--title", &title, "--label", LABEL]
                .map(str::to_owned)
                .to_vec(),
            new_issue(&workflow, &details),
        ),
    };
    if dry_run {
        println!(
            "Dry run. Would run `gh {}` with this body:\n\n{body}",
            args.join(" ")
        );
        return Ok(());
    }
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    args.extend(["--body-file", "-"]);
    let output = crate::output(root, "gh", &args, Some(&body))?;
    if !output.status.success() {
        return Err(format!(
            "`gh {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    print!("{}", String::from_utf8_lossy(&output.stdout));
    Ok(())
}

/// The jobs in `results` (`name=result` pairs) that did not pass. A skipped
/// job counts as passed: it was not needed.
fn failed_jobs(results: &str) -> Result<Vec<(&str, &str)>, String> {
    let mut failed = Vec::new();
    for pair in results.split_whitespace() {
        let (job, result) = pair
            .split_once('=')
            .ok_or(format!("RESULTS: `{pair}` is not job=result"))?;
        if !matches!(result, "success" | "skipped") {
            failed.push((job, result));
        }
    }
    Ok(failed)
}

/// The number of the open issue titled `title`, from `number title` lines.
fn open_issue(listed: &str, title: &str) -> Option<u64> {
    listed.lines().find_map(|line| {
        let (number, rest) = line.split_once(' ')?;
        (rest == title).then(|| number.parse().ok()).flatten()
    })
}

fn details(failed: &[(&str, &str)], run_url: &str, sha: &str) -> String {
    let jobs = if failed.is_empty() {
        "none (dry run)".to_owned()
    } else {
        failed
            .iter()
            .map(|(job, result)| format!("{job} ({result})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("- Run: {run_url}\n- Failed jobs: {jobs}\n- Commit: {sha}\n")
}

fn new_issue(workflow: &str, details: &str) -> String {
    format!(
        "The scheduled {workflow} workflow failed.\n\n{details}\n\
         The run log shows the failure. A simulation failure prints the seed and \
         the command to replay it.\n\n\
         Later failures add a comment here instead of opening another issue. \
         Close this issue once the cause is fixed.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_failed_and_cancelled_jobs_count() {
        let failed = failed_jobs("sim=success mutants=failure lint=skipped tests=cancelled");
        assert_eq!(
            failed.unwrap(),
            [("mutants", "failure"), ("tests", "cancelled")]
        );
        assert_eq!(failed_jobs("").unwrap(), []);
        assert_eq!(
            failed_jobs("sim").unwrap_err(),
            "RESULTS: `sim` is not job=result"
        );
    }

    #[test]
    fn finds_the_open_issue_by_exact_title() {
        let listed = "12 Nightly failed again\n40 Canary failed\n41 Nightly failed";
        assert_eq!(open_issue(listed, "Nightly failed"), Some(41));
        assert_eq!(open_issue(listed, "Canary failed"), Some(40));
        assert_eq!(open_issue(listed, "Weekly failed"), None);
        assert_eq!(open_issue("", "Nightly failed"), None);
    }

    #[test]
    fn the_body_names_the_run_jobs_and_commit() {
        let text = details(
            &[("sim", "failure"), ("mutants", "cancelled")],
            "URL",
            "abc",
        );
        assert_eq!(
            text,
            "- Run: URL\n- Failed jobs: sim (failure), mutants (cancelled)\n- Commit: abc\n"
        );
        assert!(details(&[], "URL", "abc").contains("- Failed jobs: none (dry run)\n"));
        let body = new_issue("Nightly", &text);
        assert!(body.starts_with("The scheduled Nightly workflow failed.\n\n- Run: URL\n"));
        assert!(body.ends_with("Close this issue once the cause is fixed.\n"));
    }
}
