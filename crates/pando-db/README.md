# pando-db

Copy-on-write branching for SQLite, built for AI agents and RL environments.

Pre-alpha: the API is not stable. So far it has the disk interface (`pando::io`) and the in-memory copy-on-write page map (`pando::pagemap`), with no SQLite layer yet. See the [repository](https://github.com/Diafyx/pando) for the status and plans.

Installed as `pando-db`, imported as `pando`.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
