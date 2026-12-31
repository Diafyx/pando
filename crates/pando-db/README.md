# pando-db

Copy-on-write branching for SQLite, built for AI agents and RL environments.

Pre-alpha: the API is not stable. So far it has the disk interface (`pando::io`), the in-memory copy-on-write page map (`pando::pagemap`) and a SQLite VFS that serves each branch to SQLite (`pando::vfs`). See the [repository](https://github.com/Diafyx/pando) for the status and plans.

Installed as `pando-db`, imported as `pando`.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
