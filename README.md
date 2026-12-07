<!--
NEW REPOSITORY CHECKLIST: work through this, then delete this whole comment block.

1. Replace every REPO_NAME below with the repository name, and fill in the title and description.

2. Apply the organization's repository settings (templates don't copy settings):

   gh api --method PATCH repos/Diafyx/REPO_NAME \
     -F allow_merge_commit=true -F allow_squash_merge=true -F allow_rebase_merge=false \
     -F delete_branch_on_merge=true -F allow_update_branch=true \
     -F has_wiki=false -F has_projects=false

   gh repo edit Diafyx/REPO_NAME --add-topic <topic1>,<topic2> --homepage <url>

3. Add CI: Actions tab -> New workflow -> "By Diafyx" -> pick your stack.
   Save it as .github/workflows/ci.yml so the CI badge below works.

4. Pin the toolchain version in the file the CI workflow reads:
   Node .nvmrc | Python .python-version | Go go.mod | Rust rust-toolchain.toml | JVM: edit java-version in ci.yml

5. Rename .github/dependabot.example.yml to .github/dependabot.yml (after step 3),
   then uncomment and adapt the entry for your language.

   git mv .github/dependabot.example.yml .github/dependabot.yml

6. Add language-specific ignores to .gitignore (https://github.com/github/gitignore).

7. If the copyright year in LICENSE isn't the current year, update it.
-->

# Project name

One sentence on what this project does and who it's for.

[![CI](https://github.com/Diafyx/REPO_NAME/actions/workflows/ci.yml/badge.svg)](https://github.com/Diafyx/REPO_NAME/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Overview

What problem this solves, how it works at a high level, and what makes it different.

## Getting started

### Prerequisites

- Toolchain and version (pinned in the version file at the repository root)

### Installation

```bash
git clone https://github.com/Diafyx/REPO_NAME.git
cd REPO_NAME
# install dependencies
```

## Usage

A minimal example that shows the project working.

## Development

| Command | Description |
|---|---|
| `...` | Run locally |
| `...` | Lint |
| `...` | Test |
| `...` | Build |

## Contributing

Issues and pull requests are welcome. Please read the [contributing guide](https://github.com/Diafyx/.github/blob/main/CONTRIBUTING.md) first, and open an issue before starting anything larger than a small fix.

To report a security vulnerability, follow the [security policy](https://github.com/Diafyx/.github/blob/main/SECURITY.md). Please do not open a public issue.

## License

[MIT](LICENSE) © Sepuri Sai Krishna
