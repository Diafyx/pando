# Contributing to pando

Thank you for helping. This guide explains how work moves from an issue to a merged pull request, and every rule that CI checks on the way.

By taking part, you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md). To report a security issue, see [SECURITY.md](SECURITY.md). Do not open a public issue for it.

## Principles

- **Correctness first.** pando stores other people's data. A change that is fast but can lose or mix up data is not ready.
- **Small pull requests.** One issue, one branch, one pull request. Small changes are easier to review and to revert.
- **Local checks match CI.** CI runs the same `cargo xtask` commands you run locally, so a green local run should mean a green CI run.
- **Rules live in code.** Every rule below is checked by a tool in this repository. If the guide and the tool disagree, the tool is right and the guide has a bug. Please report it.

## Setup

You need:

- [rustup](https://rustup.rs). The `rust-toolchain.toml` file picks the stable toolchain with clippy and rustfmt, so you do not pick a version yourself. If rustup does not install it the first time you run cargo, run `rustup toolchain install` in the repository.
- [uv](https://docs.astral.sh/uv/getting-started/installation/), for the Python package and the lint tools. uv installs the pinned tool versions from `uv.lock` by itself.

Optional:

- [cargo-deny](https://github.com/EmbarkStudios/cargo-deny): `cargo install cargo-deny --locked`.
- [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov), for `cargo xtask coverage`: `cargo install cargo-llvm-cov --locked`, then `rustup component add llvm-tools`.
- [cargo-semver-checks](https://github.com/obi1kenobi/cargo-semver-checks), for `cargo xtask semver`: `cargo install cargo-semver-checks --locked`.
- A nightly toolchain and [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), for `cargo xtask fuzz`: `rustup toolchain install nightly --profile minimal`, then `cargo install cargo-fuzz --locked`.
- The minimum supported Rust version, to run `cargo xtask msrv`: `rustup toolchain install 1.96 --profile minimal`.

If one of these tools or uv is missing, `cargo xtask` skips its steps and says so. CI always runs them.

## Building and testing

`cargo xtask` is the only build tool. Run `cargo xtask help` to list the commands. The main ones:

| Command | What it does |
| --- | --- |
| `cargo xtask check` | Every check below, in order. Run it before you push. |
| `cargo xtask fmt` | Checks formatting. Fix it with `cargo fmt --all`. |
| `cargo xtask lint` | Clippy on all targets and features, warnings are errors. |
| `cargo xtask test` | Tests with all features, then with none. |
| `cargo xtask doc` | Builds the docs, warnings are errors. |
| `cargo xtask files` | Each published crate's `LICENSE` and `NOTICE` match the root ones. |
| `cargo xtask filters` | Every tracked file matches a group in `.github/filters.yml`. |
| `cargo xtask deny` | Advisories, licenses and sources of dependencies (cargo-deny). |
| `cargo xtask typos` | Spelling. |
| `cargo xtask workflows` | GitHub workflows (actionlint and zizmor). |
| `cargo xtask python` | Builds the Python package, then runs ruff, mypy and pytest. |
| `cargo xtask coverage` | Rust and Python tests with coverage, then the coverage gates below. |
| `cargo xtask sim` | The simulation tests: 1,000,000 seeds, then the self-test. `--seed N` replays one seed. |
| `cargo xtask bench` | The benchmarks, compared with the merge base of `origin/main` (Linux only). |
| `cargo xtask semver` | The public Rust API against the latest release (after the first release). |
| `cargo xtask msrv` | Tests with the minimum supported Rust version. |
| `cargo xtask model` | The model tests in release mode with 100,000 cases: the page map against its reference model, the slot allocator of the durable store against its model, the durable store (with commits, reopens, crashes and failed commits) against the page store model, and the random stale cache test of the VFS. `PROPTEST_CASES=N` sets another count. CI runs it every night. |
| `cargo xtask fuzz` | Fuzzes each on-disk decoder for 60 seconds (`--time N` for N seconds). Needs nightly and cargo-fuzz. |
| `cargo xtask mutants` | Mutation testing of pando-db and pando-sim (cargo-mutants). Slow; CI runs it every night. |
| `cargo xtask pr-size` | The size label your branch will get. |

Set `UV_PYTHON` to test the Python package with another version, for example `UV_PYTHON=3.10 cargo xtask python`.

All commands use `--locked`. If you change a dependency, commit the updated `Cargo.lock` or `uv.lock` in the same pull request.

### Supported versions

- Rust: edition 2024, minimum version 1.96 (`rust-version` in `Cargo.toml`).
- Python: 3.10 and newer.
- OS: Linux, macOS and Windows.

### Testing standard

- Every change in behaviour comes with tests.
- A bug fix includes a test that fails without the fix.
- Coverage gates, for the Rust code in `crates/`:
  - Total line coverage is at least **95%**.
  - **Every changed line** that can run is covered by a test.

  The Python tests count too: `cargo xtask coverage` builds the Python extension with coverage turned on and runs pytest against it. It lists any changed lines no test runs, and writes the full report to `target/coverage/lcov.info`. xtask is tooling and is not measured.
- Tests must be deterministic. A test that fails at random gets the `flaky` label and is fixed or removed, not ignored.

### Simulation tests

All disk access in pando goes through the traits in `pando::io`. The `pando-sim` crate implements them with a simulated disk that, chosen by a seed, fails operations, loses syncs, crashes at any point and tears writes in half. The same seed always does the same thing, on every OS.

- `cargo xtask sim` runs a fixed list of seeds, then a self-test that checks the harness still catches a store with a known bug.
- `--start N --seeds M` runs `M` seeds from seed `N`, to test seeds that other runs did not.
- When a seed fails, the message shows the seed and the exact command to replay it, for example `cargo xtask sim --store careful --seed 1234`.
- Code that writes to disk must follow the rules in the `pando::io` docs. The main one: a write is durable only after a later `sync` returns `Ok`.
- If you change the simulation on purpose, the test `same_result_on_every_platform` fails with the new digest. Update the value in the same pull request.

### Fuzzing

`fuzz/` holds one [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) target per on-disk decoder: `superblock`, `map_node` and `catalog_node`. Each one decodes any input of up to 4096 bytes, padded with zeros to a block. If the input decodes, the target checks that encoding it gives back the same bytes. The superblock target also tries each input with its checksum fixed, so the fuzzer reaches the checks after it.

`fuzz/` is a workspace of its own, because cargo-fuzz needs nightly Rust. `cargo xtask` and CI do not build it. To fuzz:

```sh
cargo xtask fuzz                                         # each target for 60 seconds
cargo xtask fuzz --time 300                              # each target for 5 minutes
cargo +nightly fuzz run map_node -- -max_len=4096        # one target until it fails or you stop it
cargo +nightly fuzz run map_node fuzz/artifacts/map_node/<file>   # replay a crash
```

A crash input is saved in `fuzz/artifacts/<target>/`. Fix the bug and add the input as a unit test in `crates/pando-db/src/store/format/tests.rs`; the corpus and artifacts folders are not committed.

### Benchmarks

The benchmarks in `crates/pando-bench` count CPU instructions with [Gungraun](https://github.com/gungraun/gungraun), which runs each one once under Valgrind. The same code gives the same count every time, so a small slowdown shows up even on a busy CI runner. Time spent inside the operating system, such as the disk flush in `sync`, is not counted.

- `cargo xtask bench` builds the merge base of `origin/main` in `target/bench/base`, runs its benchmarks, then runs yours and fails if one of them runs more than **2%** more instructions. Set `COMPARE` to compare with another branch.
- It needs Linux, Valgrind and `gungraun-runner` at the same version as `gungraun` in `crates/pando-bench/Cargo.toml`. CI runs it on every Rust change and puts the report in the job summary.
- If a change makes code slower on purpose, explain why in the pull request. A maintainer then adds the `bench:accept` label and re-runs all jobs: the bench job still reports, but a slowdown no longer fails it.

## Issues

Every change starts with an issue, so the work is agreed on before anyone writes code.

- Search the open issues first.
- For a large change, wait for a maintainer to agree on the approach before you start.
- A maintainer sets the labels, the milestone and, for a large piece of work, a parent umbrella issue. New issues get `status/triage` until then.

## Branches

Name your branch `<type>/<issue>-<slug>`:

- `<type>` is a commit type from the table below, and must match the type in the pull request title.
- `<issue>` is the issue number, and the pull request must link that issue.
- `<slug>` is a few lowercase words or digits joined with `-`.

For example: `feat/26-branch-api`, `fix/41-reset-cache`.

## Commits

Every commit must be:

- **Signed** with an SSH or GPG key, so GitHub shows it as "Verified". See [GitHub's guide to commit signing](https://docs.github.com/en/authentication/managing-commit-signature-verification/signing-commits).
- **Signed off.** Add a `Signed-off-by:` line with `git commit -s`. It means you certify the [Developer Certificate of Origin](https://developercertificate.org): you have the right to submit the change under the project's license. The name and email in the line must be your real ones.

A CI check for both rules is planned. Until then, maintainers check them during review.

Write commit messages in the [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/) style. Pull requests are squash-merged, so the pull request title becomes the commit on `main`. The title is what matters most.

## Pull requests

The `pr-hygiene` check reads your pull request and lists every rule it breaks, with what to do about it. It runs again whenever you edit the title, the description, the labels or the milestone.

### Title

The title must be `type(scope): summary`:

- `type` is one of the types below.
- `scope` is one of the areas below, or `deps` for a dependency update. The scope is required.
- Add `!` before the colon for a breaking change, for example `feat(core)!: rename Branch::fork`.
- The summary does not end with a full stop.

| Type | Use it for | Label |
| --- | --- | --- |
| `feat` | A new capability | `type/feature` |
| `fix` | A bug fix | `type/bug` or `type/security` |
| `perf` | A performance improvement | `type/perf` |
| `refactor` | A code change that neither fixes a bug nor adds a feature | `type/refactor` |
| `test` | Tests only | `type/test` |
| `docs` | Documentation | `type/docs` |
| `ci` | CI, workflows and repository automation | `type/ci` |
| `build` | Build system, packaging or dependencies | `type/build` |
| `chore` | Maintenance with no code change | `type/chore` |
| `revert` | Reverting an earlier change | the label of what it reverts |

### Description

- Link the issue with a closing keyword, for example `Closes #26`. The issue must be open, and it must be the issue in your branch name. Links inside code or HTML comments do not count, as on GitHub.
- Keep every heading of the pull request template. Write "N/A" under a heading that does not apply.

### Labels and milestone

- Exactly one `type/*` label, matching the title type as in the table above.
- At least one `area/*` label, including the one for the title scope (a `deps` scope needs no matching label).
- The same milestone as the linked issue. A `ci:failure` issue is opened without one, so its milestone is not compared.

Maintainers set labels and milestones, so a first-time contributor can leave them to us.

### Size

The `pr-size` job counts added plus deleted lines and sets one `size/*` label for you. Files marked `linguist-generated` in `.gitattributes`, such as `Cargo.lock` and `uv.lock`, do not count.

| Label | Changed lines |
| --- | --- |
| `size/S` | up to 100 |
| `size/M` | 101 to 300 |
| `size/L` | 301 to 700 |
| `size/XL` | 701 to 1500 |
| `size/XXL` | more than 1500 |

A `size/XXL` pull request fails unless its "Why is this PR large?" section explains why. Split the change if you can.

### Bots

Dependabot and release-please pull requests skip the branch, issue and template rules. Their titles and labels are still checked.

Dependabot (`.github/dependabot.yml`) looks for new versions of the Rust crates, the Python tools and the GitHub actions every Monday. Minor and patch updates share one pull request per ecosystem, and each major update gets its own. A version must be 14 days old, except for a security fix.

The tool versions in the workflow `env` blocks, such as `CARGO_DENY_VERSION`, still need a manual change: Dependabot cannot see them. The `bench` job takes the `gungraun-runner` version from `Cargo.lock`, so a `gungraun` update needs nothing more.

## CI

Every pull request must pass one check: `ci-gate`. It passes when every job that should run has passed.

To save time, CI picks jobs from the files you changed (see `.github/filters.yml`):

- A change to Rust code runs the Rust, Python, coverage, semver, sim and bench jobs.
- A change to Python code runs the Python and coverage jobs.
- A change to the workflows or the build files runs everything.
- The `lint` job always runs.

Every tracked file must match a group in `.github/filters.yml`. If you add a file that matches none, `cargo xtask filters` fails and tells you which file. Add it to the right group.

GitHub has few macOS runners, so pull requests skip macOS with Rust 1.96 and with Python 3.10. Those jobs run after every merge and every day. Add the `ci:full` label to run every job on every OS, for example when you change platform-specific code.

### Nightly and canary

Two scheduled workflows run checks that are too slow or too early for a pull request. They do not gate pull requests.

- **Nightly** (`.github/workflows/nightly.yml`), every night: 50,000,000 simulation seeds, new ones each night, 100,000 cases of the model tests (the page map, the slot allocator, the durable store and the stale cache test of the VFS), and mutation testing. Mutation testing makes small changes to the code, such as `<` to `<=`, and fails if one of them passes every test. Exclude a change in `.cargo/mutants.toml` only when no test can catch it, with a comment that says why.
- **Canary** (`.github/workflows/canary.yml`), every Monday: the tests with Rust beta and nightly, Clippy with Rust beta, and the Python package with the next CPython pre-release.

A failure opens one issue labelled `ci:failure`, such as "Nightly failed", or adds a comment to it if it is still open. Close the issue after the fix. To see the issue a failure would open, start the workflow by hand with `dry-run` checked.

### Security scanning

Both put what they find in the repository's Security tab.

- **CodeQL** looks for security bugs in the Rust code, the Python code and the workflows. It uses GitHub's default setup, so it has no workflow file; a maintainer changes it in the repository settings.
- **OpenSSF Scorecard** (`.github/workflows/scorecard.yml`) rates how the repository is run, such as pinned actions and token permissions. It runs after every merge and every Tuesday, and the result is public on [scorecard.dev](https://scorecard.dev/viewer/?uri=github.com/Diafyx/pando).

## Labels

All labels are defined in `.github/labels.yml` and synced to GitHub when that file changes on `main`. A label that is not in the file is deleted, so add new labels there.

| Group | Labels | Meaning |
| --- | --- | --- |
| Type | `type/*` | Kind of change. One per issue and pull request. |
| Area | `area/*` | Part of the project. Also the allowed title scopes. |
| Size | `size/*` | An estimate on issues, the real count on pull requests. |
| Priority | `priority/P0`, `P1`, `P2` | Drop everything, this milestone, nice to have. |
| Status | `status/*` | Triage, blocked, or needs a maintainer decision. |
| Other | `ci:full`, `flaky`, `breaking-change`, `good first issue`, ... | See the label descriptions on GitHub. |

The areas are: `core`, `storage`, `vfs`, `python`, `sim`, `bench`, `ci`, `docs` and `release`.

## Milestones

Work is grouped into [milestones](https://github.com/Diafyx/pando/milestones), done in order:

1. **bootstrap**: the repository rules, CI and tooling.
2. **spike**: prove the core idea in memory and publish the numbers.
3. **v0.1.0**: the first release on crates.io and PyPI.

Large pieces of work have an umbrella issue (label `umbrella`) with sub-issues.

## Releases

The version lives in `Cargo.toml` (`[workspace.package]`). Every crate and the Python package take the same version. The `version` of `pando-vfs-ffi` in `[workspace.dependencies]` must equal it, and release-please updates both.

pando follows [Semantic Versioning](https://semver.org). Before 1.0.0, a breaking change raises the minor version (0.1.0 to 0.2.0), and a `feat` raises the patch version (0.1.0 to 0.1.1).

Once a version is on crates.io, the `semver` job fails a pull request that changes the public Rust API in a way the next version number does not allow. Until the first release it is skipped.

### How a release happens

[release-please](https://github.com/googleapis/release-please) reads the commit titles on `main`, which is one more reason the title rules matter.

1. After each merge, it opens or updates one release pull request, `chore(release): release X.Y.Z`. That pull request sets the version in `Cargo.toml` and `Cargo.lock` and adds the new entries to `CHANGELOG.md`. The changelog lists `feat`, `fix`, `perf`, `revert` and `docs`. Other types are left out.
2. A maintainer merges it when it is time to release. release-please then creates the tag `vX.Y.Z` and a draft GitHub Release.
3. `.github/workflows/release.yml` runs the whole CI suite on every OS. It then builds the wheels, the sdist and the crates (`pando-vfs-ffi` and `pando-db`), writes the SBOMs (CycloneDX) and signs build provenance attestations.
4. The jobs that publish to crates.io and PyPI wait for a maintainer to approve them, in the `crates-io` and `pypi` environments.
5. When both are published, every file goes into the draft release, and the release is published.

If a job fails, fix the cause and re-run the failed jobs. Nothing reaches a registry before the approval. The crates.io job publishes `pando-vfs-ffi` first, because `pando-db` depends on it. If it fails after that upload, a re-run skips the crate that is already on crates.io.

### Dry run

A dry run does only step 3: it builds everything a release would and uploads the files as workflow artifacts. It publishes nothing. It runs:

- by hand: **Actions**, **Release**, **Run workflow**,
- on every pull request that changes `release.yml`, `release-please-config.json` or `.release-please-manifest.json`, which includes the release pull request.

A dry run from a fork stops before the attestations, because a fork gets no signing token.

### First release

Trusted Publishing needs no stored token, but crates.io only allows it for a crate that already exists. pando publishes two crates, `pando-vfs-ffi` and `pando-db`, so the first release needs these steps once:

1. On crates.io, create an API token with the `publish-new` scope, limited to the crates `pando-vfs-ffi` and `pando-db`, that expires in a day.
2. Add it as the secret `CRATES_IO_TOKEN` in the `crates-io` environment. The publish job uses it when it is set.
3. After the release, delete the secret and revoke the token. Then add a Trusted Publisher on crates.io for each of the two crates: repository `Diafyx/pando`, workflow `release.yml`, environment `crates-io`.

The same steps apply once to any crate published for the first time later.

PyPI allows a pending Trusted Publisher for a new project, so add one for `pando-db` before the first release: owner `Diafyx`, repository `pando`, workflow `release.yml`, environment `pypi`.

### Checking a download

Every release file has a signed build provenance attestation. To check one, with the [GitHub CLI](https://cli.github.com):

```sh
gh attestation verify pando_db-0.1.0.tar.gz --repo Diafyx/pando
```

Each release also has the SBOMs (`*.cdx.json`) and the attestation bundles (`*.sigstore.json`).
