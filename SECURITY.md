# Security policy

## Supported versions

pando has no release yet. Until 0.1.0 is out, fixes go to the `main` branch only.

After that, only the latest release gets security fixes. A fix ships as a new patch release, for example 0.1.1 after 0.1.0. Older releases do not get fixes, so please upgrade.

| Version              | Supported |
| -------------------- | --------- |
| Latest 0.x release   | Yes       |
| Older releases       | No        |

## Reporting a vulnerability

Please do not report security issues in public issues, pull requests or discussions.

Report them privately through GitHub: <https://github.com/Diafyx/pando/security/advisories/new>. Only the maintainers can see the report.

Please include:

- What the issue is and what an attacker could do with it.
- The pando version or commit, your OS, and the Rust or Python version.
- Steps or code that show the issue.

## What happens next

- We aim to reply within 7 days to confirm we got the report.
- We work on a fix in a private advisory and keep you updated there.
- When the fix is released, we publish the advisory. We credit you unless you ask us not to.

## What counts

pando stores SQLite databases. These are in scope:

- Reading or changing data in a branch through another branch.
- Data loss or corruption that a crafted input or file can cause.
- Memory safety bugs, such as a crash in `unsafe` code.

A bug in SQLite itself belongs to the [SQLite project](https://sqlite.org/support.html). If you are not sure where an issue belongs, report it here and we will help.
