//! The filter guard: every tracked file must match a group in
//! `.github/filters.yml`.
//!
//! CI picks its jobs from the groups that the changed files match (see
//! `select`). A file that matches no group would select no job, so a new
//! folder could slip past CI unnoticed. This guard fails instead.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use crate::select;

/// The filters file, relative to the workspace root.
pub const FILE: &str = ".github/filters.yml";

/// Groups of path patterns, by group name.
pub type Groups = BTreeMap<String, Vec<String>>;

/// Checks the tracked files against the filters file.
pub fn check(root: &Path) -> Result<(), String> {
    let text = crate::read_text(&root.join(FILE))?;
    let groups = parse(&text)?;
    check_names(&groups)?;
    let missing = unmatched(&tracked_files(root)?, &groups);
    if missing.is_empty() {
        println!("Every tracked file matches a group in {FILE}.");
        return Ok(());
    }
    for name in &missing {
        eprintln!("{name} matches no group in {FILE}");
    }
    Err(format!(
        "{} file(s) match no group. Add them to a group in {FILE}.",
        missing.len()
    ))
}

/// Parses the subset of YAML that the filters file uses: top-level group
/// names, each followed by a list of patterns, quoted with `'` or bare.
///
/// Anything else is an error, so the file cannot drift into syntax that this
/// parser reads differently from dorny/paths-filter.
pub fn parse(text: &str) -> Result<Groups, String> {
    let mut groups = Groups::new();
    let mut current: Option<String> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim_end();
        if line.is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let unsupported = || format!("{FILE} line {}: unsupported syntax: {raw}", index + 1);
        if let Some(name) = group_name(line) {
            if groups.contains_key(name) {
                return Err(format!("{FILE}: group `{name}` appears twice"));
            }
            groups.insert(name.to_owned(), Vec::new());
            current = Some(name.to_owned());
        } else if let Some(pattern) = list_item(line) {
            let name = current.as_ref().ok_or_else(unsupported)?;
            validate_pattern(pattern)?;
            groups
                .get_mut(name)
                .expect("the current group exists")
                .push(pattern.to_owned());
        } else {
            return Err(unsupported());
        }
    }
    if let Some((name, _)) = groups.iter().find(|(_, patterns)| patterns.is_empty()) {
        return Err(format!("{FILE}: group `{name}` has no patterns"));
    }
    Ok(groups)
}

/// `name:` at the start of the line, with a name of letters, digits, `_` and `-`.
fn group_name(line: &str) -> Option<&str> {
    let name = line.strip_suffix(':')?;
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then_some(name)
}

/// An indented `- pattern` or `- 'pattern'`.
fn list_item(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start().len();
    if indent == 0 {
        return None;
    }
    let item = line.trim_start().strip_prefix("- ")?.trim_start();
    let pattern = match item.strip_prefix('\'') {
        Some(rest) => rest.strip_suffix('\'')?,
        None => item,
    };
    let valid = !pattern.is_empty() && !pattern.contains(['\'', ' ', '\t', '#']);
    valid.then_some(pattern)
}

/// Allows only `*`, `?`, and `**` as a whole path segment, the part of
/// picomatch syntax that [`glob_match`] implements.
fn validate_pattern(pattern: &str) -> Result<(), String> {
    let bad_char = pattern.contains(['[', ']', '{', '}', '!', '(', ')', '+', '@', '\\']);
    let bad_globstar = pattern
        .split('/')
        .any(|seg| seg.contains("**") && seg != "**");
    if bad_char || bad_globstar || pattern.starts_with('/') {
        return Err(format!(
            "{FILE}: unsupported pattern `{pattern}`. Use only `*`, `?` and `**` as a whole segment."
        ));
    }
    Ok(())
}

/// Fails if the file's group names differ from the groups that `select` knows.
fn check_names(groups: &Groups) -> Result<(), String> {
    let unknown: Vec<&str> = groups
        .keys()
        .map(String::as_str)
        .filter(|name| !select::GROUPS.contains(name))
        .collect();
    let missing: Vec<&str> = select::GROUPS
        .iter()
        .copied()
        .filter(|name| !groups.contains_key(*name))
        .collect();
    if unknown.is_empty() && missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the groups in {FILE} must be exactly the groups in xtask/src/select.rs. \
         Unknown: [{}]. Missing: [{}].",
        unknown.join(", "),
        missing.join(", ")
    ))
}

/// Returns the files that match no pattern of any group.
pub fn unmatched(files: &[String], groups: &Groups) -> Vec<String> {
    let patterns: Vec<&str> = groups.values().flatten().map(String::as_str).collect();
    files
        .iter()
        .filter(|file| !patterns.iter().any(|pattern| glob_match(pattern, file)))
        .cloned()
        .collect()
}

/// Matches a path against a glob, as picomatch does with `dot: true`: `*`
/// and `?` stay inside one path segment, and a `**` segment matches zero or
/// more whole segments.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    match_segments(&pattern, &path)
}

fn match_segments(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| match_segments(rest, &path[skip..])),
        Some((segment, rest)) => path.split_first().is_some_and(|(name, path_rest)| {
            match_segment(segment.as_bytes(), name.as_bytes()) && match_segments(rest, path_rest)
        }),
    }
}

/// Matches one segment: `*` is any run of characters, `?` is one character.
fn match_segment(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|skip| match_segment(rest, &name[skip..])),
        Some((b'?', rest)) => !name.is_empty() && match_segment(rest, &name[utf8_len(name[0])..]),
        Some((byte, rest)) => name.first() == Some(byte) && match_segment(rest, &name[1..]),
    }
}

/// The length of the UTF-8 character that starts with this byte.
fn utf8_len(first: u8) -> usize {
    match first.leading_ones() {
        2 => 2,
        3 => 3,
        4 => 4,
        _ => 1,
    }
}

/// Every file tracked by git, with forward slashes.
fn tracked_files(root: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("could not start `git`: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "`git ls-files` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| "`git ls-files` printed a path that is not UTF-8".to_owned())?;
    Ok(text
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    #[test]
    fn parses_groups_comments_and_both_item_forms() {
        let groups = parse(
            "# comment\nrust:\n  - 'crates/**'\n  # note\n  - Cargo.toml\n\ndocs:\n  - '**/*.md'\n",
        )
        .unwrap();
        assert_eq!(groups["rust"], ["crates/**", "Cargo.toml"]);
        assert_eq!(groups["docs"], ["**/*.md"]);
    }

    #[test]
    fn rejects_unsupported_syntax() {
        for text in [
            "rust: ['crates/**']\n",
            "  - 'crates/**'\n",
            "rust:\n  - 'crates/{a,b}/**'\n",
            "rust:\n  - '!crates/**'\n",
            "rust:\n  - 'crates/a**'\n",
            "rust:\n  - 'crates/**' # comment\n",
            "rust:\n  nested:\n    - 'a'\n",
            "rust:\ndocs:\n  - '*.md'\n",
            "rust:\n  - a\nrust:\n  - b\n",
        ] {
            assert!(parse(text).is_err(), "accepted: {text:?}");
        }
    }

    #[test]
    fn matches_like_picomatch_with_dot_files() {
        let cases = [
            ("crates/**", "crates/pando-db/src/lib.rs", true),
            ("crates/**", "xtask/src/main.rs", false),
            ("**/*.md", "README.md", true),
            ("**/*.md", "crates/pando-db/README.md", true),
            ("**/*.md", "README.mdx", false),
            (".github/**", ".github/workflows/ci.yml", true),
            ("*.toml", "Cargo.toml", true),
            ("*.toml", "xtask/Cargo.toml", false),
            ("Cargo.?ock", "Cargo.lock", true),
            ("LICENSE", "LICENSE", true),
            ("LICENSE", "crates/pando-db/LICENSE", false),
            ("**", ".gitignore", true),
            ("a/**/b", "a/b", true),
            ("a/**/b", "a/x/y/b", true),
        ];
        for (pattern, path, expected) in cases {
            assert_eq!(glob_match(pattern, path), expected, "{pattern} vs {path}");
        }
    }

    #[test]
    fn reports_files_outside_every_group() {
        let groups = parse("rust:\n  - 'crates/**'\ndocs:\n  - '**/*.md'\n").unwrap();
        let tracked = files(&["crates/a/src/lib.rs", "README.md", "new-folder/file.txt"]);
        assert_eq!(unmatched(&tracked, &groups), ["new-folder/file.txt"]);
    }

    #[test]
    fn group_names_must_match_the_selector() {
        let mut groups: Groups = select::GROUPS
            .iter()
            .map(|&name| (name.to_owned(), vec!["x".to_owned()]))
            .collect();
        assert!(check_names(&groups).is_ok());
        groups.insert("extra".to_owned(), vec!["x".to_owned()]);
        assert!(check_names(&groups).is_err());
        groups.remove("extra");
        groups.remove("rust");
        assert!(check_names(&groups).is_err());
    }
}
