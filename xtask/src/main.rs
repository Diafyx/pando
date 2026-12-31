//! The pando build tool. Run it with `cargo xtask <command>`.
//!
//! `cargo xtask check` runs every check a pull request runs that needs no
//! extra toolchain. CI calls the same commands, so local runs and CI cannot
//! drift apart.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

mod bench;
mod coverage;
mod filters;
mod hygiene;
mod report;
mod select;
mod size;

/// One command: its name, a short description, and the function that runs it.
struct Task {
    name: &'static str,
    about: &'static str,
    run: fn(&Path) -> Result<(), String>,
}

const TASKS: &[Task] = &[
    Task {
        name: "check",
        about: "Run every check below up to python",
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
        name: "coverage",
        about: "Measure test coverage and check the coverage gates (cargo-llvm-cov)",
        run: coverage::run,
    },
    Task {
        name: "semver",
        about: "Check the public API against the last release (cargo-semver-checks)",
        run: semver,
    },
    Task {
        name: "sim",
        about: "Run the simulation tests; `--seed N` replays one seed",
        run: sim,
    },
    Task {
        name: "model",
        about: "Run the model tests with 100,000 cases (PROPTEST_CASES overrides)",
        run: model,
    },
    Task {
        name: "bench",
        about: "Run the benchmarks and compare them with the merge base (Gungraun)",
        run: bench::run,
    },
    Task {
        name: "fuzz",
        about: "Fuzz the on-disk decoders, 60 seconds each (`--time N` for N seconds)",
        run: fuzz,
    },
    Task {
        name: "mutants",
        about: "Check that the tests catch small changes to the code (cargo-mutants)",
        run: mutants,
    },
    Task {
        name: "msrv",
        about: "Run the tests with the minimum supported Rust version",
        run: msrv,
    },
    Task {
        name: "pr-size",
        about: "Print the size label for the changes since origin/main",
        run: size::run,
    },
    Task {
        name: "ci-select",
        about: "Pick the CI jobs for the changed paths (CI only)",
        run: select::run,
    },
    Task {
        name: "pr-hygiene",
        about: "Check a pull request against the pull request rules (CI only)",
        run: hygiene::run,
    },
    Task {
        name: "ci-failure",
        about: "Open or update the tracking issue of a failed scheduled run (CI only)",
        run: report::run,
    },
];

/// The crates whose packages must carry the root license files.
const PUBLISHED_CRATES: &[&str] = &["crates/pando-db", "crates/pando-vfs-ffi"];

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
        println!("  {:<10}  {}", task.name, task.about);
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

pub(crate) fn uv_missing() -> Result<bool, String> {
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
    let version = workspace_value(root, "rust-version")?;
    run(
        root,
        "rustup",
        &["run", &version, "cargo", "xtask", "test"],
        &[],
    )
}

/// Seeds that `cargo xtask sim` runs by default, about a minute on a CI
/// runner. The same seeds every time, so a failure never depends on luck.
const SIM_SEEDS: &str = "1000000";

/// Runs the simulation in release mode. With no arguments it runs
/// [`SIM_SEEDS`] seeds and the self-test; otherwise it passes the arguments
/// to `pando-sim`, such as `--seed 42` or `--store careless`.
fn sim(root: &Path) -> Result<(), String> {
    let extra: Vec<String> = env::args().skip(2).collect();
    let base = [
        "run",
        "--quiet",
        "--release",
        "--locked",
        "--package",
        "pando-sim",
        "--",
    ];
    let runs: Vec<Vec<&str>> = if extra.is_empty() {
        vec![vec!["--seeds", SIM_SEEDS], vec!["--self-test"]]
    } else {
        vec![extra.iter().map(String::as_str).collect()]
    };
    for args in runs {
        let all: Vec<&str> = base.iter().copied().chain(args).collect();
        cargo(root, &all, &[])?;
    }
    Ok(())
}

/// Cases the nightly run of the model tests tries.
const MODEL_CASES: &str = "100000";

/// Runs the model tests in release mode with [`MODEL_CASES`] cases, or with
/// `PROPTEST_CASES` if it is set: the page map against its reference model
/// (`pagemap_model`), the slot allocator against its model (`space_model`),
/// the durable store against the page store model (`durable_model`) and
/// the random stale cache test of the VFS (`vfs_stale`). A plain
/// `cargo xtask test` runs the same tests with fewer cases: proptest's
/// default of 256, and 64 for `vfs_stale`.
fn model(root: &Path) -> Result<(), String> {
    let cases = env::var("PROPTEST_CASES").unwrap_or_else(|_| MODEL_CASES.to_owned());
    cargo(
        root,
        &[
            "test",
            "--release",
            "--locked",
            "--package",
            "pando-db",
            "--test",
            "pagemap_model",
            "--test",
            "space_model",
            "--test",
            "durable_model",
            "--test",
            "vfs_stale",
        ],
        &[("PROPTEST_CASES", &cases)],
    )
}

/// The fuzz targets in `fuzz/`, one per on-disk decoder.
const FUZZ_TARGETS: &[&str] = &["superblock", "map_node", "catalog_node"];

/// Seconds `cargo xtask fuzz` runs each target, unless `--time N` is given.
const FUZZ_SECONDS: &str = "60";

/// Runs each fuzz target in turn with cargo-fuzz, which needs a nightly
/// toolchain. A crash stops the run; libFuzzer saves the input in
/// `fuzz/artifacts/<target>/` and prints how to replay it.
fn fuzz(root: &Path) -> Result<(), String> {
    let extra: Vec<String> = env::args().skip(2).collect();
    let seconds = match extra.as_slice() {
        [] => FUZZ_SECONDS,
        [flag, n] if flag == "--time" && n.parse::<u32>().is_ok() => n.as_str(),
        _ => return Err("usage: cargo xtask fuzz [--time SECONDS]".to_owned()),
    };
    if tool_missing(
        "cargo",
        &["+nightly", "fuzz", "--version"],
        "rustup toolchain install nightly, then cargo install cargo-fuzz --locked",
    )? {
        return Ok(());
    }
    let time = format!("-max_total_time={seconds}");
    for target in FUZZ_TARGETS {
        // Plain `cargo`, not $CARGO: `+nightly` needs the rustup proxy.
        run(
            root,
            "cargo",
            &[
                "+nightly",
                "fuzz",
                "run",
                target,
                "--",
                &time,
                "-max_len=4096",
            ],
            &[],
        )?;
    }
    Ok(())
}

/// The crates that mutation testing changes. Not xtask, which is the build
/// tool, and not pando-python, which pytest tests: cargo-mutants runs only
/// `cargo test`. Settings and exclusions are in `.cargo/mutants.toml`.
const MUTANT_CRATES: &[&str] = &["pando-db", "pando-sim"];

/// Runs cargo-mutants, which changes the code in small ways and fails if a
/// change passes every test. The lists of results are in
/// `target/mutants/mutants.out`.
fn mutants(root: &Path) -> Result<(), String> {
    if tool_missing(
        "cargo",
        &["mutants", "--version"],
        "cargo install cargo-mutants --locked",
    )? {
        return Ok(());
    }
    let output = bench::target_dir(root).join("mutants");
    let output = output.to_string_lossy();
    let mut args = vec!["mutants", "--no-shuffle", "--output", &output];
    for krate in MUTANT_CRATES {
        args.extend(["--package", krate]);
    }
    cargo(root, &args, &[])
}

/// The version before the first release. The first release raises it, so
/// from then on there is a published version to compare with.
const UNRELEASED: &str = "0.0.0";

/// Compares the public API of each published crate with its latest version
/// on crates.io, and fails if a change needs a bigger version bump.
fn semver(root: &Path) -> Result<(), String> {
    let version = workspace_value(root, "version")?;
    if version == UNRELEASED {
        println!("Skipped: version {UNRELEASED} means nothing is released yet to compare with.");
        return Ok(());
    }
    if tool_missing(
        "cargo",
        &["semver-checks", "--version"],
        "cargo install cargo-semver-checks --locked",
    )? {
        return Ok(());
    }
    for krate in PUBLISHED_CRATES {
        cargo(
            root,
            &[
                "semver-checks",
                "--manifest-path",
                &format!("{krate}/Cargo.toml"),
            ],
            &[],
        )?;
    }
    Ok(())
}

/// Reads `key = "value"` from the root `Cargo.toml`, such as `rust-version`.
fn workspace_value(root: &Path, key: &str) -> Result<String, String> {
    let manifest = read_text(&root.join("Cargo.toml"))?;
    let prefix = format!("{key} = ");
    manifest
        .lines()
        .find_map(|line| line.trim().strip_prefix(prefix.as_str()))
        .map(|value| value.trim_matches('"').to_owned())
        .ok_or_else(|| format!("{key} is missing from the root Cargo.toml"))
}

/// Runs the cargo that started this program, so every step uses the same toolchain.
pub(crate) fn cargo(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<(), String> {
    let program = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    run(root, &program, args, envs)
}

pub(crate) fn run(
    root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<(), String> {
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

/// Runs a program with extra environment variables and returns what it
/// printed to standard output. Fails if the program fails.
pub(crate) fn stdout(
    root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<String, String> {
    let line = format!("{program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .envs(envs.iter().copied())
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("could not start `{program}`: {e}"))?;
    if !output.status.success() {
        return Err(format!("`{line}` failed ({})", output.status));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("`{line}` printed non-UTF-8"))
}

/// Runs a program and captures its output, whether it succeeds or not.
pub(crate) fn output(
    root: &Path,
    program: &str,
    args: &[&str],
    stdin: Option<&str>,
) -> Result<Output, String> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start `{program}`: {e}"))?;
    // Write stdin from another thread, so a child that fills its output pipe
    // before reading all its input cannot block both sides.
    let pipe = child.stdin.take();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || match (stdin, pipe) {
            (Some(text), Some(mut pipe)) => pipe.write_all(text.as_bytes()),
            _ => Ok(()),
        });
        let output = child
            .wait_with_output()
            .map_err(|e| format!("could not run `{program}`: {e}"))?;
        writer
            .join()
            .expect("the stdin writer does not panic")
            .map_err(|e| format!("could not write to `{program}`: {e}"))?;
        Ok(output)
    })
}

/// Appends text to the file that an environment variable names, such as
/// `GITHUB_OUTPUT`. Does nothing when the variable is not set.
pub(crate) fn append_env_file(name: &str, text: &str) -> Result<(), String> {
    let Some(path) = env::var_os(name) else {
        return Ok(());
    };
    OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| format!("could not write {name}: {e}"))
}

/// Returns `Ok(true)` when an optional tool is missing on a developer machine,
/// so the step is skipped. In CI (the `CI` variable is set) a missing tool is an error.
pub(crate) fn tool_missing(
    program: &str,
    version_args: &[&str],
    install: &str,
) -> Result<bool, String> {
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
