//! Copy-on-write branching for SQLite, built for AI agents and RL environments.
//!
//! pando is pre-alpha. The public parts so far are [`io`], the disk
//! interface that the simulation tests plug into, and [`pagemap`], the
//! in-memory copy-on-write page map that each branch reads and writes.

#![forbid(unsafe_code)]

pub mod io;
pub mod pagemap;
