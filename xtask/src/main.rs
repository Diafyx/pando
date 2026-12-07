//! The pando build tool. Run it with `cargo xtask <command>`.
//!
//! `cargo xtask check` runs every check a pull request runs that needs no
//! extra toolchain. CI calls the same commands, so local runs and CI cannot
//! drift apart.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

mod filters;
mod select;

/// One command: its name, a short description, and the function that runs it.
struct Task {
    name: &'static str,
    about: &'static str,
    run: fn(&Path) -> Result<(), String>,
}

const TASKS: &[Task] = &[
    Task {
        name: "check",
        about: "Run every check below except msrv and ci-select",
        run: check,
    },
    Task {
        name: "fmt",
        about: "Check formatting",
        run: fmt,
    },
    Task {
        name: "lint",
        about: "Run clippy with warnings as errors",
        run: lint,
    },
    Task {
        name: "test",
        about: "Run the tests with all features and with none",
        run: test,
    },
    Task {
        name: "doc",
        about: "Build the docs with warnings as errors",
        run: doc,
    },
    Task {
        name: "files",
        about: "Check that each crate's license files match the root",
        run: files,
    },
    Task {
        name: "filters",
        about: "Check that every tracked file matches a group in .github/filters.yml",
        run: filters::check,
    },
    Task {
        name: "deny",
        about: "Check advisories, licenses and sources (cargo-deny)",
        run: deny,
    },
    Task {
        name: "typos",
        about: "Check spelling (typos)",
        run: typos,
    },
    Task {
        name: "workflows",
        about: "Check the GitHub workflows (actionlint and zizmor)",
        run: workflows,
    },
    Task {
        name: "python",
        about: "Build the Python package and run ruff, mypy and pytest (uv)",
        run: python,
    },
    Task {
        name: "msrv",
        about: "Run the tests with the minimum supported Rust version",
        run: msrv,
    },
    Task {
        name: "ci-select",
        about: "Pick the CI jobs for the changed paths (CI only)",
        run: select::run,
    },
];

/// The crates whose packages must carry the root license files.
const PUBLISHED_CRATES: &[&str] = &["crates/pando-db"];

fn main() -> ExitCode {
    let root = workspace_root();
    match env::args().nth(1).as_deref() {
        None | Some("help" | "-h" | "--help") => {
            help();
            ExitCode::SUCCESS
        }
        Some(name) => {
            let Some(task) = TASKS.iter().find(|t| t.name == name) else {
                eprintln!("error: unknown command `{name}`");
                help();
                return ExitCode::FAILURE;
            };
            match (task.run)(&root) {
                Ok(()) => ExitCode::SUCCESS,
                Err(message) => {
                    eprintln!("error: {message}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn help() {
    println!("Usage: cargo xtask <command>");
    println!();
    println!("Commands:");
    for task in TASKS {
        println!("  {:<9}  {}", task.name, task.about);
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask is a direct child of the workspace root")
        .to_path_buf()
}

fn check(root: &Path) -> Result<(), String> {
    for name in [
        "fmt",
        "lint",
        "test",
        "doc",
        "files",
        "filters",
        "deny",
        "typos",
        "workflows",
        "python",
    ] {
        println!();
        println!("== {name}");
        let task = TASKS
            .iter()
            .find(|t| t.name == name)
            .expect("every step is a task");
        (task.run)(root)?;
    }
    println!();
    println!("All checks passed.");
    Ok(())
}

fn fmt(root: &Path) -> Result<(), String> {
    cargo(root, &["fmt", "--all", "--check"], &[])
}

fn lint(root: &Path) -> Result<(), String> {
    cargo(
        root,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--locked",
            "--",
            "-D",
            "warnings",
        ],
        &[],
    )
}

fn test(root: &Path) -> Result<(), String> {
    cargo(
        root,
        &["test", "--workspace", "--all-features", "--locked"],
        &[],
    )?;
    cargo(
        root,
        &["test", "--workspace", "--no-default-features", "--locked"],
        &[],
    )
}

fn doc(root: &Path) -> Result<(), String> {
    cargo(
        root,
        &[
            "doc",
            "--workspace",
            "--no-deps",
            "--all-features",
            "--locked",
        ],
        &[("RUSTDOCFLAGS", "-D warnings")],
    )
}

fn files(root: &Path) -> Result<(), String> {
    for krate in PUBLISHED_CRATES {
        for name in ["LICENSE", "NOTICE"] {
            let expected = read(&root.join(name))?;
            let actual = read(&root.join(krate).join(name))?;
            if expected != actual {
                return Err(format!(
                    "{krate}/{name} differs from the root {name}. Copy the root file over it."
                ));
            }
        }
    }
    println!("The license files of every published crate match the root.");
    Ok(())
}

fn deny(root: &Path) -> Result<(), String> {
    if tool_missing(
        "cargo",
        &["deny", "--version"],
        "cargo install cargo-deny --locked",
    )? {
        return Ok(());
    }
    cargo(root, &["deny", "--all-features", "check"], &[])
}

fn typos(root: &Path) -> Result<(), String> {
    uv_tool(root, &["typos"])
}

/// zizmor runs its online audits too when `GH_TOKEN` is set, as in CI.
fn workflows(root: &Path) -> Result<(), String> {
    uv_tool(root, &["actionlint"])?;
    uv_tool(root, &["zizmor", ".github"])
}

/// Runs a tool from the uv `lint` group, at the version in `uv.lock`. The
/// tools run in a temporary environment with Python 3.11 or newer, whatever
/// `UV_PYTHON` says, and the Python package is not built.
fn uv_tool(root: &Path, tool: &[&str]) -> Result<(), String> {
    if uv_missing()? {
        return Ok(());
    }
    let mut args = vec![
        "run",
        "--locked",
        "--isolated",
        "--only-group",
        "lint",
        "--python",
        ">=3.11",
    ];
    args.extend_from_slice(tool);
    run(root, "uv", &args, &[])
}

fn uv_missing() -> Result<bool, String> {
    tool_missing(
        "uv",
        &["--version"],
        "see https://docs.astral.sh/uv/getting-started/installation/",
    )
}

/// Builds the extension into the uv environment and runs the Python gates.
/// `UV_PYTHON` picks the Python version (for example `3.10`), and
/// `UV_PROJECT_ENVIRONMENT` the environment folder (default `.venv`).
fn python(root: &Path) -> Result<(), String> {
    if uv_missing()? {
        return Ok(());
    }
    run(root, "uv", &["sync", "--locked"], &[])?;
    for step in [
        &["python", "--version"][..],
        &["ruff", "format", "--check"],
        &["ruff", "check"],
        &["mypy"],
        &["pytest"],
    ] {
        let mut args = vec!["run", "--locked", "--no-sync"];
        args.extend_from_slice(step);
        run(root, "uv", &args, &[])?;
    }
    Ok(())
}

/// Runs `cargo xtask test` with the toolchain named by `rust-version`, which
/// must be installed (`rustup toolchain install <version> --profile minimal`).
fn msrv(root: &Path) -> Result<(), String> {
    let manifest = read_text(&root.join("Cargo.toml"))?;
    let version = manifest
        .lines()
        .find_map(|line| line.trim().strip_prefix("rust-version = "))
        .map(|value| value.trim_matches('"').to_owned())
        .ok_or("rust-version is missing from the root Cargo.toml")?;
    run(
        root,
        "rustup",
        &["run", &version, "cargo", "xtask", "test"],
        &[],
    )
}

/// Runs the cargo that started this program, so every step uses the same toolchain.
fn cargo(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<(), String> {
    let program = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    run(root, &program, args, envs)
}

fn run(root: &Path, program: &str, args: &[&str], envs: &[(&str, &str)]) -> Result<(), String> {
    let shown = Path::new(program)
        .file_stem()
        .map_or(program.into(), |stem| stem.to_string_lossy());
    let line = std::iter::once(shown.as_ref())
        .chain(args.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    println!("$ {line}");
    let status = Command::new(program)
        .args(args)
        .envs(envs.iter().copied())
        .current_dir(root)
        .status()
        .map_err(|e| format!("could not start `{shown}`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{line}` failed ({status})"))
    }
}

/// Returns `Ok(true)` when an optional tool is missing on a developer machine,
/// so the step is skipped. In CI (the `CI` variable is set) a missing tool is an error.
fn tool_missing(program: &str, version_args: &[&str], install: &str) -> Result<bool, String> {
    let found = Command::new(program)
        .args(version_args)
        .output()
        .is_ok_and(|output| output.status.success());
    if found {
        Ok(false)
    } else if env::var_os("CI").is_some() {
        Err(format!(
            "`{program} {}` is not available. Install it with: {install}",
            version_args[0]
        ))
    } else {
        println!("Skipped: not installed. CI runs this step. To run it here: {install}");
        Ok(true)
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("could not read {}: {e}", path.display()))
}

pub(crate) fn read_text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("could not read {}: {e}", path.display()))
}
