//! The pull request size: a `size/*` label from the changed lines, and the
//! rule that a `size/XXL` pull request explains why it is large.
//!
//! Counts added plus deleted lines between the merge base of `COMPARE`
//! (default `origin/main`) and `HEAD`, except files marked
//! `linguist-generated` in `.gitattributes`, such as the lock files.
//! `PR_BODY` names a file with the pull request description. Writes
//! `label=<label>` to the file in `GITHUB_OUTPUT` when it is set.

use std::env;
use std::path::Path;

use crate::hygiene::strip_comments;

/// The largest number of changed lines for each label, smallest first.
const SIZES: &[(u64, &str)] = &[
    (100, "size/S"),
    (300, "size/M"),
    (700, "size/L"),
    (1500, "size/XL"),
];
const XXL: &str = "size/XXL";
const WHY_HEADING: &str = "### Why is this PR large?";
const EMPTY_ANSWERS: &[&str] = &["", "n/a", "na", "no", "none"];

pub fn run(root: &Path) -> Result<(), String> {
    let compare = env::var("COMPARE").unwrap_or_else(|_| "origin/main".to_owned());
    let body = match env::var_os("PR_BODY") {
        Some(path) => crate::read_text(Path::new(&path))?,
        None => String::new(),
    };
    let lines = changed_lines(root, &compare)?;
    let label = size_label(lines);
    println!("{lines} changed lines since {compare}: {label}");
    crate::append_env_file("GITHUB_OUTPUT", &format!("label={label}\n"))?;
    if label == XXL && !why_large_filled(&body) {
        return Err(format!(
            "a {XXL} pull request needs a filled-in \"{}\" section",
            &WHY_HEADING[4..]
        ));
    }
    Ok(())
}

fn size_label(lines: u64) -> &'static str {
    SIZES
        .iter()
        .find(|(limit, _)| lines <= *limit)
        .map_or(XXL, |(_, label)| label)
}

/// Changed lines between the merge base of `compare` and `HEAD`, without the
/// generated files.
fn changed_lines(root: &Path, compare: &str) -> Result<u64, String> {
    let range = format!("{compare}...HEAD");
    let numstat = git(
        root,
        &["diff", "--numstat", "-z", "--no-renames", &range],
        None,
    )?;
    let changed = parse_numstat(&numstat)?;
    if changed.is_empty() {
        return Ok(0);
    }
    let paths: Vec<&str> = changed.iter().map(|(path, _)| path.as_str()).collect();
    let attrs = git(
        root,
        &["check-attr", "-z", "--stdin", "linguist-generated"],
        Some(&paths.join("\0")),
    )?;
    let generated = parse_check_attr(&attrs);
    Ok(changed
        .iter()
        .filter(|(path, _)| !generated.contains(&path.as_str()))
        .map(|(_, lines)| lines)
        .sum())
}

/// Each path in `git diff --numstat -z` output, with its added plus deleted
/// lines. Binary files show `-` and count as zero.
fn parse_numstat(text: &str) -> Result<Vec<(String, u64)>, String> {
    let mut changed = Vec::new();
    for record in text.split('\0').filter(|record| !record.is_empty()) {
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(format!(
                "unexpected `git diff --numstat` record: {record:?}"
            ));
        };
        let mut lines = 0;
        for count in [added, deleted].into_iter().filter(|count| *count != "-") {
            lines += count
                .parse::<u64>()
                .map_err(|_| format!("unexpected `git diff --numstat` record: {record:?}"))?;
        }
        changed.push((path.to_owned(), lines));
    }
    Ok(changed)
}

/// The paths that `git check-attr -z` reports as set.
fn parse_check_attr(text: &str) -> Vec<&str> {
    let fields: Vec<&str> = text.split('\0').collect();
    fields
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|triple| matches!(triple[2], "set" | "true"))
        .map(|triple| triple[0])
        .collect()
}

/// Whether the "Why is this PR large?" section has a real answer.
fn why_large_filled(body: &str) -> bool {
    let Some((_, rest)) = body.split_once(WHY_HEADING) else {
        return false;
    };
    let section: Vec<&str> = rest
        .lines()
        .take_while(|line| !["# ", "## ", "### "].iter().any(|h| line.starts_with(h)))
        .collect();
    let answer = strip_comments(&section.join("\n")).trim().to_lowercase();
    !EMPTY_ANSWERS.contains(&answer.trim_end_matches('.'))
}

fn git(root: &Path, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let output = crate::output(root, "git", args, stdin)?;
    if !output.status.success() {
        return Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("`git {}` printed non-UTF-8", args[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_by_changed_lines() {
        let cases = [
            (0, "size/S"),
            (100, "size/S"),
            (101, "size/M"),
            (300, "size/M"),
            (301, "size/L"),
            (700, "size/L"),
            (701, "size/XL"),
            (1500, "size/XL"),
            (1501, "size/XXL"),
        ];
        for (lines, label) in cases {
            assert_eq!(size_label(lines), label, "{lines}");
        }
    }

    #[test]
    fn parses_numstat_and_check_attr() {
        let numstat = concat!(
            "10\t2\tsrc/a.rs\0",
            "-\t-\timg.png\0",
            "3\t0\tdir/with\ttab.txt\0",
        );
        assert_eq!(
            parse_numstat(numstat).unwrap(),
            [
                ("src/a.rs".to_owned(), 12),
                ("img.png".to_owned(), 0),
                ("dir/with\ttab.txt".to_owned(), 3)
            ]
        );
        assert!(parse_numstat("x\t1\ta\0").is_err());
        let attrs =
            "Cargo.lock\0linguist-generated\0set\0src/a.rs\0linguist-generated\0unspecified\0";
        assert_eq!(parse_check_attr(attrs), ["Cargo.lock"]);
    }

    #[test]
    fn why_large_needs_a_real_answer() {
        let body = |answer: &str| {
            format!("### Why is this PR large?\n\n{answer}\n\n### Checklist\n\n- [x] a\n")
        };
        for empty in ["", "N/A", "n/a.", "None", "no", "<!-- Explain here -->"] {
            assert!(!why_large_filled(&body(empty)), "{empty:?}");
        }
        assert!(why_large_filled(&body("One generated schema file.")));
        assert!(!why_large_filled("no heading"));
    }
}
