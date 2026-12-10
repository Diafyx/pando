//! The pull request rules: title, branch name, linked open issue, labels,
//! milestone and template headings.
//!
//! The `pr-hygiene` workflow runs this with `GITHUB_REPOSITORY`, `PR_NUMBER`
//! and `GH_TOKEN` set. It reads the pull request as it is now through the
//! `gh` command, lists every broken rule with what to do about it, and fails
//! if any rule is broken.

use std::collections::BTreeMap;
use std::env;
use std::path::Path;

/// The Conventional Commits types a title and a branch may use.
const TYPES: &[&str] = &[
    "feat", "fix", "perf", "refactor", "test", "docs", "ci", "build", "chore", "revert",
];

/// The areas, without the `area/` prefix. They are also the title scopes.
const AREAS: &[&str] = &[
    "core", "storage", "vfs", "python", "sim", "bench", "ci", "docs", "release",
];

/// The scope for dependency updates, which have no area of their own.
const DEPS_SCOPE: &str = "deps";

/// The headings of the pull request template, all required.
const HEADINGS: &[&str] = &[
    "### What changes were proposed in this pull request?",
    "### Why are the changes needed?",
    "### Does this PR introduce _any_ user-facing change?",
    "### How was this patch tested?",
    "### Does this PR potentially affect any of the following?",
    "### Why is this PR large?",
    "### Checklist",
];

/// Branches of the bots whose pull requests skip the branch, issue and
/// template rules.
const BOT_BRANCH_PREFIXES: &[&str] = &["dependabot/", "release-please--"];

/// The words that link an issue, as GitHub reads them. Longest first, so
/// `closes` is not read as `close`.
const LINK_WORDS: &[&str] = &[
    "resolves", "resolved", "resolve", "closes", "closed", "close", "fixes", "fixed", "fix",
];

/// The `type/*` labels that a title type accepts. A revert takes the label of
/// what it reverts, so it accepts any.
fn type_labels(kind: &str) -> &'static [&'static str] {
    match kind {
        "feat" => &["type/feature"],
        "fix" => &["type/bug", "type/security"],
        "perf" => &["type/perf"],
        "refactor" => &["type/refactor"],
        "test" => &["type/test"],
        "docs" => &["type/docs"],
        "ci" => &["type/ci"],
        "build" => &["type/build"],
        "chore" => &["type/chore"],
        _ => &[],
    }
}

/// The parts of a pull request that the rules look at.
#[derive(Debug, Default)]
struct PullRequest {
    title: String,
    branch: String,
    body: String,
    labels: Vec<String>,
    milestone: Option<String>,
    author_is_bot: bool,
}

/// A linked issue as the GitHub API reports it.
#[derive(Debug)]
struct Issue {
    open: bool,
    is_pull_request: bool,
    /// Opened by `cargo xtask ci-failure`, which sets no milestone.
    is_ci_failure: bool,
    milestone: Option<String>,
}

/// A title split into `type(scope)!: summary`.
struct Title<'a> {
    kind: &'a str,
    scope: &'a str,
    summary: &'a str,
}

/// Reads the pull request and its linked issues, then checks every rule.
pub fn run(root: &Path) -> Result<(), String> {
    let repo = required_env("GITHUB_REPOSITORY")?;
    let number = required_env("PR_NUMBER")?;
    let pr = fetch_pull_request(root, &repo, &number)?;
    let mut issues = BTreeMap::new();
    if !is_exempt_bot(&pr) {
        for issue in linked_issues(&pr.body) {
            issues.insert(issue, fetch_issue(root, &repo, issue)?);
        }
    }
    let problems = check(&pr, &issues);
    let text = render(&problems);
    crate::append_env_file("GITHUB_STEP_SUMMARY", &text)?;
    if problems.is_empty() {
        print!("{text}");
        Ok(())
    } else {
        eprint!("{text}");
        Err(format!("{} pull request rule(s) broken", problems.len()))
    }
}

fn required_env(name: &str) -> Result<String, String> {
    env::var(name).map_err(|_| format!("{name} is not set. This command is for CI."))
}

/// Returns every broken rule, each with what to do about it.
fn check(pr: &PullRequest, issues: &BTreeMap<u64, Option<Issue>>) -> Vec<String> {
    let mut problems = check_title(pr);
    problems.extend(check_labels(pr));
    if is_exempt_bot(pr) {
        return problems;
    }
    problems.extend(check_branch(pr, issues));
    problems.extend(check_issues(pr, issues));
    problems.extend(check_template(pr));
    problems
}

/// A Dependabot or release-please pull request. Both conditions must hold,
/// so naming a branch like a bot's skips nothing.
fn is_exempt_bot(pr: &PullRequest) -> bool {
    pr.author_is_bot
        && BOT_BRANCH_PREFIXES
            .iter()
            .any(|prefix| pr.branch.starts_with(prefix))
}

fn parse_title(title: &str) -> Option<Title<'_>> {
    let (kind, rest) = title.split_once('(')?;
    let (scope, rest) = rest.split_once(')')?;
    let rest = rest.strip_prefix('!').unwrap_or(rest);
    let summary = rest.strip_prefix(": ")?;
    let valid = TYPES.contains(&kind)
        && !scope.is_empty()
        && scope
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && summary.chars().next().is_some_and(|c| !c.is_whitespace());
    valid.then_some(Title {
        kind,
        scope,
        summary,
    })
}

/// Splits `<type>/<issue>-<slug>` into the type and the issue number.
fn parse_branch(branch: &str) -> Option<(&str, u64)> {
    let (kind, rest) = branch.split_once('/')?;
    let (issue, slug) = rest.split_once('-')?;
    let valid = TYPES.contains(&kind)
        && !issue.starts_with('0')
        && slug.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    if !valid || !issue.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((kind, issue.parse().ok()?))
}

fn check_title(pr: &PullRequest) -> Vec<String> {
    let Some(title) = parse_title(&pr.title) else {
        return vec![format!(
            "Title `{}` is not `type(scope): summary`. Types: {}. Scopes: {}, {DEPS_SCOPE}. \
             Add `!` before the colon for a breaking change.",
            pr.title,
            TYPES.join(", "),
            AREAS.join(", "),
        )];
    };
    let mut problems = Vec::new();
    if !AREAS.contains(&title.scope) && title.scope != DEPS_SCOPE {
        problems.push(format!(
            "Title scope `{}` is not allowed. Use an area ({}) or `{DEPS_SCOPE}`.",
            title.scope,
            AREAS.join(", "),
        ));
    }
    if title.summary.ends_with('.') {
        problems.push("Title summary ends with a full stop. Remove it.".to_owned());
    }
    problems
}

fn check_labels(pr: &PullRequest) -> Vec<String> {
    let mut problems = Vec::new();
    let types: Vec<&str> = pr
        .labels
        .iter()
        .map(String::as_str)
        .filter(|label| label.starts_with("type/"))
        .collect();
    let title = parse_title(&pr.title);
    if types.len() == 1 {
        if let Some(title) = &title {
            let expected = type_labels(title.kind);
            if !expected.is_empty() && !expected.contains(&types[0]) {
                let wanted: Vec<String> = expected.iter().map(|l| format!("`{l}`")).collect();
                problems.push(format!(
                    "Label `{}` does not match title type `{}`. Use {}.",
                    types[0],
                    title.kind,
                    wanted.join(" or "),
                ));
            }
        }
    } else {
        problems.push(format!(
            "Set exactly one `type/*` label (found {}).",
            types.len()
        ));
    }
    if !pr.labels.iter().any(|label| label.starts_with("area/")) {
        problems.push("Add at least one `area/*` label.".to_owned());
    }
    if let Some(title) = &title {
        let label = format!("area/{}", title.scope);
        if AREAS.contains(&title.scope) && !pr.labels.contains(&label) {
            problems.push(format!(
                "Title scope `{}` needs the `{label}` label.",
                title.scope
            ));
        }
    }
    problems
}

fn check_branch(pr: &PullRequest, issues: &BTreeMap<u64, Option<Issue>>) -> Vec<String> {
    let Some((kind, issue)) = parse_branch(&pr.branch) else {
        return vec![format!(
            "Branch `{}` is not `<type>/<issue-number>-<short-slug>`, for example `feat/12-branch-api`.",
            pr.branch
        )];
    };
    let mut problems = Vec::new();
    if let Some(title) = parse_title(&pr.title)
        && title.kind != kind
    {
        problems.push(format!(
            "Branch type `{kind}` does not match title type `{}`.",
            title.kind
        ));
    }
    if !issues.is_empty() && !issues.contains_key(&issue) {
        problems.push(format!(
            "Branch issue #{issue} is not linked in the description. Add `Closes #{issue}`."
        ));
    }
    problems
}

fn check_issues(pr: &PullRequest, issues: &BTreeMap<u64, Option<Issue>>) -> Vec<String> {
    if issues.is_empty() {
        return vec!["Link an open issue in the description, for example `Closes #12`.".to_owned()];
    }
    let mut problems = Vec::new();
    if pr.milestone.is_none() {
        problems.push("Set the milestone of the linked issue on this pull request.".to_owned());
    }
    for (number, issue) in issues {
        match issue {
            None
            | Some(Issue {
                is_pull_request: true,
                ..
            }) => {
                problems.push(format!("#{number} is not an issue in this repository."));
            }
            Some(Issue { open: false, .. }) => {
                problems.push(format!(
                    "#{number} is closed. Link an open issue, or reopen it."
                ));
            }
            Some(issue) => {
                if let Some(milestone) = &pr.milestone
                    && !issue.is_ci_failure
                    && issue.milestone.as_ref() != Some(milestone)
                {
                    problems.push(format!(
                        "Milestone `{milestone}` differs from #{number}'s milestone `{}`. \
                             Use the issue's milestone.",
                        issue.milestone.as_deref().unwrap_or("none"),
                    ));
                }
            }
        }
    }
    problems
}

fn check_template(pr: &PullRequest) -> Vec<String> {
    HEADINGS
        .iter()
        .filter(|heading| !pr.body.lines().any(|line| line.trim() == **heading))
        .map(|heading| {
            format!(
                "Restore the template heading \"{heading}\". Write \"N/A\" under it if it does not apply."
            )
        })
        .collect()
}

/// The issue numbers after a linking word (`Closes #12`, `fixes: #3`),
/// sorted and without repeats. Like GitHub, it skips HTML comments, code
/// blocks and inline code.
fn linked_issues(body: &str) -> Vec<u64> {
    let text = strip_code(&strip_comments(body)).to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut numbers = Vec::new();
    for start in 0..bytes.len() {
        if !text.is_char_boundary(start) || (start > 0 && is_word_byte(bytes[start - 1])) {
            continue;
        }
        let Some(word) = LINK_WORDS.iter().find(|w| text[start..].starts_with(**w)) else {
            continue;
        };
        let mut at = start + word.len();
        if bytes.get(at) == Some(&b':') {
            at += 1;
        }
        let spaces = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        at += spaces;
        if spaces == 0 || bytes.get(at) != Some(&b'#') {
            continue;
        }
        at += 1;
        let digits = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let ends_word = bytes.get(at + digits).is_none_or(|&b| !is_word_byte(b));
        if digits > 0
            && bytes[at] != b'0'
            && ends_word
            && let Ok(number) = text[at..at + digits].parse()
        {
            numbers.push(number);
        }
    }
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Removes `<!-- ... -->` comments. An unclosed comment runs to the end.
pub fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = rest[start + 4..]
            .find("-->")
            .map_or("", |end| &rest[start + 4 + end + 3..]);
    }
    out.push_str(rest);
    out
}

/// Removes fenced code blocks (between ```` ``` ```` or `~~~` lines) and
/// inline code spans. A backtick without a partner on its line stays text.
fn strip_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"]
            .into_iter()
            .find(|marker| trimmed.starts_with(marker));
        match (fence, marker) {
            (None, Some(marker)) => fence = Some(marker),
            (Some(open), Some(marker)) if open == marker => fence = None,
            (Some(_), _) => {}
            (None, None) => {
                out.push_str(&strip_code_spans(line));
                out.push('\n');
            }
        }
    }
    out
}

/// Removes code spans from one line: a run of backticks up to the next run
/// of the same length, as in Markdown. A run without a partner stays text.
fn strip_code_spans(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let ticks = after.len() - after.trim_start_matches('`').len();
        let body = &after[ticks..];
        if let Some(end) = find_run(body, ticks) {
            rest = &body[end + ticks..];
        } else {
            out.push_str(&after[..ticks]);
            rest = body;
        }
    }
    out.push_str(rest);
    out
}

/// The byte offset of the first run of exactly `ticks` backticks.
fn find_run(text: &str, ticks: usize) -> Option<usize> {
    let mut at = 0;
    while let Some(offset) = text[at..].find('`') {
        let start = at + offset;
        let run = text[start..].len() - text[start..].trim_start_matches('`').len();
        if run == ticks {
            return Some(start);
        }
        at = start + run;
    }
    None
}

/// Formats the result for the job summary.
fn render(problems: &[String]) -> String {
    if problems.is_empty() {
        return "### pr-hygiene: passed\n\nThis pull request follows every rule.\n".to_owned();
    }
    let mut text = "### pr-hygiene: failed\n\nFix these, then the check runs again:\n\n".to_owned();
    for problem in problems {
        text.push_str("- ");
        text.push_str(problem);
        text.push('\n');
    }
    text
}

/// Reads the pull request now, not as the event saw it. Creating a pull
/// request with labels and a milestone fires several events within seconds,
/// and each run should see the finished pull request.
fn fetch_pull_request(root: &Path, repo: &str, number: &str) -> Result<PullRequest, String> {
    let path = format!("repos/{repo}/pulls/{number}");
    let fields = gh_api(
        root,
        &path,
        r#".title, .head.ref, (.milestone.title // ""), .user.type, (.labels[].name)"#,
    )?
    .ok_or_else(|| format!("pull request #{number} not found in {repo}"))?;
    let mut lines = fields.lines();
    let mut next = || lines.next().unwrap_or_default().to_owned();
    let (title, branch, milestone, user_type) = (next(), next(), next(), next());
    let labels = lines.map(str::to_owned).collect();
    let body = gh_api(root, &path, r#".body // """#)?.unwrap_or_default();
    Ok(PullRequest {
        title,
        branch,
        body,
        labels,
        milestone: (!milestone.is_empty()).then_some(milestone),
        author_is_bot: user_type == "Bot",
    })
}

/// Looks up an issue. `None` if it does not exist.
fn fetch_issue(root: &Path, repo: &str, number: u64) -> Result<Option<Issue>, String> {
    let fields = gh_api(
        root,
        &format!("repos/{repo}/issues/{number}"),
        &format!(
            r#".state, (.milestone.title // ""), has("pull_request"), any(.labels[]; .name == "{}")"#,
            crate::report::LABEL,
        ),
    )?;
    Ok(fields.map(|fields| {
        let lines: Vec<&str> = fields.lines().collect();
        let field = |i: usize| lines.get(i).copied().unwrap_or_default();
        Issue {
            open: field(0) == "open",
            milestone: (!field(1).is_empty()).then(|| field(1).to_owned()),
            is_pull_request: field(2) == "true",
            is_ci_failure: field(3) == "true",
        }
    }))
}

/// `gh api <path> --jq <filter>`. `None` if the API answers 404.
fn gh_api(root: &Path, path: &str, filter: &str) -> Result<Option<String>, String> {
    let output = crate::output(root, "gh", &["api", path, "--jq", filter], None)?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout);
        return Ok(Some(text.strip_suffix('\n').unwrap_or(&text).to_owned()));
    }
    let error = String::from_utf8_lossy(&output.stderr);
    if error.contains("HTTP 404") {
        return Ok(None);
    }
    Err(format!("`gh api {path}` failed: {}", error.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "Closes #6\n\n\
        ### What changes were proposed in this pull request?\n\nX\n\n\
        ### Why are the changes needed?\n\nX\n\n\
        ### Does this PR introduce _any_ user-facing change?\n\nNo\n\n\
        ### How was this patch tested?\n\nX\n\n\
        ### Does this PR potentially affect any of the following?\n\nNo\n\n\
        ### Why is this PR large?\n\nN/A\n\n\
        ### Checklist\n\n- [x] Done\n";

    fn good() -> PullRequest {
        PullRequest {
            title: "ci(ci): add pr-hygiene".to_owned(),
            branch: "ci/6-pr-hygiene".to_owned(),
            body: BODY.to_owned(),
            labels: vec![
                "type/ci".to_owned(),
                "area/ci".to_owned(),
                "size/L".to_owned(),
            ],
            milestone: Some("bootstrap".to_owned()),
            author_is_bot: false,
        }
    }

    fn open_issue(milestone: &str) -> Issue {
        Issue {
            open: true,
            is_pull_request: false,
            is_ci_failure: false,
            milestone: Some(milestone.to_owned()),
        }
    }

    fn problems(pr: &PullRequest) -> Vec<String> {
        let issues = linked_issues(&pr.body)
            .into_iter()
            .map(|n| (n, Some(open_issue("bootstrap"))))
            .collect();
        check(pr, &issues)
    }

    /// Asserts exactly one broken rule, whose message contains `needle`.
    fn assert_one(pr: &PullRequest, needle: &str) {
        let found = problems(pr);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains(needle), "{found:#?}");
    }

    #[test]
    fn a_good_pull_request_passes() {
        assert_eq!(problems(&good()), Vec::<String>::new());
        let breaking = PullRequest {
            title: "ci(ci)!: drop a job".to_owned(),
            ..good()
        };
        assert_eq!(problems(&breaking), Vec::<String>::new());
    }

    #[test]
    fn titles() {
        for title in [
            "ci: no scope",
            "ci(ci):no space",
            "ci(ci): ",
            "CI(ci): upper case type",
            "feature(core): unknown type",
            "ci(Ci): upper case scope",
        ] {
            let pr = PullRequest {
                title: title.to_owned(),
                ..good()
            };
            assert!(
                problems(&pr)
                    .iter()
                    .any(|p| p.contains("is not `type(scope): summary`")),
                "{title}"
            );
        }
        let pr = PullRequest {
            title: "ci(api): x".to_owned(),
            ..good()
        };
        assert_one(&pr, "scope `api` is not allowed");
        let pr = PullRequest {
            title: "ci(ci): x.".to_owned(),
            ..good()
        };
        assert_one(&pr, "full stop");
    }

    #[test]
    fn labels() {
        let mut pr = good();
        pr.labels.retain(|l| l != "type/ci");
        assert_one(&pr, "exactly one `type/*` label (found 0)");
        pr.labels
            .extend(["type/ci".to_owned(), "type/bug".to_owned()]);
        assert_one(&pr, "found 2");
        let pr = PullRequest {
            labels: vec!["type/docs".to_owned(), "area/ci".to_owned()],
            ..good()
        };
        assert_one(&pr, "does not match title type `ci`. Use `type/ci`");
        let pr = PullRequest {
            labels: vec!["type/ci".to_owned()],
            ..good()
        };
        let found = problems(&pr);
        assert!(found.iter().any(|p| p.contains("at least one `area/*`")));
        assert!(
            found
                .iter()
                .any(|p| p.contains("needs the `area/ci` label"))
        );
        let pr = PullRequest {
            title: "build(deps): bump a crate".to_owned(),
            branch: "build/6-bump".to_owned(),
            labels: vec!["type/build".to_owned(), "area/ci".to_owned()],
            ..good()
        };
        assert_eq!(problems(&pr), Vec::<String>::new());
        let pr = PullRequest {
            title: "revert(ci): undo a change".to_owned(),
            branch: "revert/6-undo".to_owned(),
            ..good()
        };
        assert_eq!(problems(&pr), Vec::<String>::new());
    }

    #[test]
    fn branches() {
        for branch in [
            "main",
            "ci/pr-hygiene",
            "ci/06-x",
            "ci/6-",
            "ci/6-Upper",
            "ci/6-a--b",
            "feature/6-x",
        ] {
            let pr = PullRequest {
                branch: branch.to_owned(),
                ..good()
            };
            assert_one(&pr, "is not `<type>/<issue-number>-<short-slug>`");
        }
        let pr = PullRequest {
            branch: "docs/6-pr-hygiene".to_owned(),
            ..good()
        };
        assert_one(&pr, "Branch type `docs` does not match title type `ci`");
        let pr = PullRequest {
            branch: "ci/7-pr-hygiene".to_owned(),
            ..good()
        };
        assert_one(&pr, "Branch issue #7 is not linked");
    }

    #[test]
    fn issues_and_milestones() {
        let pr = PullRequest {
            body: BODY.replace("Closes #6", "Part of #6"),
            ..good()
        };
        let found = check(&pr, &BTreeMap::new());
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains("Link an open issue"));

        let issue = |open, is_pull_request, milestone: &str| Issue {
            open,
            is_pull_request,
            is_ci_failure: false,
            milestone: Some(milestone.to_owned()),
        };
        let cases = [
            (None, "is not an issue"),
            (Some(issue(true, true, "bootstrap")), "is not an issue"),
            (Some(issue(false, false, "bootstrap")), "is closed"),
            (
                Some(issue(true, false, "spike")),
                "differs from #6's milestone `spike`",
            ),
        ];
        for (found_issue, needle) in cases {
            let found = check(&good(), &BTreeMap::from([(6, found_issue)]));
            assert_eq!(found.len(), 1, "{found:#?}");
            assert!(found[0].contains(needle), "{found:#?}");
        }
        let pr = PullRequest {
            milestone: None,
            ..good()
        };
        assert_one(&pr, "Set the milestone");
    }

    #[test]
    fn ci_failure_issues_need_no_matching_milestone() {
        let check_issue = |open, is_ci_failure| {
            let issue = Issue {
                open,
                is_pull_request: false,
                is_ci_failure,
                milestone: None,
            };
            let issues = BTreeMap::from([(6, Some(open_issue("bootstrap"))), (7, Some(issue))]);
            check(&good(), &issues)
        };
        assert_eq!(check_issue(true, true), Vec::<String>::new());

        let found = check_issue(true, false);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains("differs from #7's milestone `none`"));

        let found = check_issue(false, true);
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].contains("#7 is closed"));
    }

    #[test]
    fn template_headings() {
        let pr = PullRequest {
            body: BODY.replace("### Why is this PR large?\n", ""),
            ..good()
        };
        assert_one(
            &pr,
            "Restore the template heading \"### Why is this PR large?\"",
        );
    }

    /// The real template has exactly the headings the check requires, so a
    /// pull request that keeps the template passes.
    #[test]
    fn template_file_matches_headings() {
        let template = include_str!("../../.github/PULL_REQUEST_TEMPLATE.md");
        let found: Vec<&str> = template
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("### "))
            .collect();
        assert_eq!(found, HEADINGS);
        let pr = PullRequest {
            body: template.to_owned(),
            ..good()
        };
        assert_eq!(check_template(&pr), Vec::<String>::new());
    }

    #[test]
    fn bots_skip_branch_issue_and_template_rules_only() {
        let bot = PullRequest {
            title: "build(deps): bump zizmor".to_owned(),
            branch: "dependabot/uv/zizmor-1.34.0".to_owned(),
            body: "Bumps zizmor.".to_owned(),
            labels: vec!["type/build".to_owned(), "area/ci".to_owned()],
            milestone: None,
            author_is_bot: true,
        };
        assert_eq!(check(&bot, &BTreeMap::new()), Vec::<String>::new());
        let human = PullRequest {
            author_is_bot: false,
            ..bot
        };
        assert!(check(&human, &BTreeMap::new()).len() > 2);
    }

    #[test]
    fn finds_linked_issues() {
        assert_eq!(linked_issues("Closes #6"), [6]);
        assert_eq!(
            linked_issues("fixes: #3, resolved  #12 and CLOSES\n#3"),
            [3, 12]
        );
        assert_eq!(linked_issues("Closed #1. Fix #2"), [1, 2]);
        for text in [
            "Part of #6",
            "closes#6",
            "encloses #6",
            "closes #06",
            "closes #6a",
            "<!-- Closes #6 -->",
            "Tests cover `fixes: #3` too",
            "```\nCloses #6\n```",
            "~~~text\ncloses #6\n~~~",
        ] {
            assert_eq!(linked_issues(text), Vec::<u64>::new(), "{text}");
        }
    }

    #[test]
    fn strips_code() {
        assert_eq!(strip_code("a `b` c ``d`` e"), "a  c  e\n");
        assert_eq!(strip_code("one ` alone"), "one ` alone\n");
        assert_eq!(strip_code("``a ` b`` c"), " c\n");
        assert_eq!(strip_code("x\n```rust\ny\n```\nz"), "x\nz\n");
        assert_eq!(linked_issues("`code` Closes #6"), [6]);
    }

    #[test]
    fn strips_comments() {
        assert_eq!(strip_comments("a<!-- b -->c<!-- d"), "ac");
        assert_eq!(strip_comments("no comment"), "no comment");
    }
}
