# pando-vfs-ffi

The SQLite VFS glue of [pando](https://github.com/Diafyx/pando). It registers a SQLite VFS and turns every callback into a call on a safe Rust trait, so a VFS can be written with no unsafe code. It holds all of pando's unsafe code.

It builds on `libsqlite3-sys` with its bundled SQLite and pre-generated bindings, so a build needs no libclang.

Pre-alpha, made for pando's own use.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
