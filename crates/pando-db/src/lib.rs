//! Copy-on-write branching for SQLite, built for AI agents and RL environments.
//!
//! pando is pre-alpha. The public parts so far are [`io`], the disk
//! interface that the simulation tests plug into, [`pagemap`], the
//! in-memory copy-on-write page map that each branch reads and writes, and
//! [`vfs`], which serves the branches to SQLite. [`store`] holds the parts
//! of durable storage built so far: the on-disk format, its checksum, the
//! slot allocator and the crash-safe durable store.

#![forbid(unsafe_code)]

pub mod io;
pub mod pagemap;
pub mod store;
pub mod vfs;
