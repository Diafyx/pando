# pando

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/Diafyx/pando/badge)](https://scorecard.dev/viewer/?uri=github.com/Diafyx/pando)

Copy-on-write branching for SQLite, built for AI agents and RL environments.

The goal: fork a SQLite database in microseconds, whatever its size, and use each fork as an ordinary SQLite database. Thousands of live branches in one process, with read speed that does not depend on how deep the branches go.

## Status

Pre-alpha. There is no usable code or release yet. Work is tracked in the [milestones](https://github.com/Diafyx/pando/milestones).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). To report a security issue, see [SECURITY.md](SECURITY.md).

## License

pando is licensed under the [Apache License, Version 2.0](LICENSE).
