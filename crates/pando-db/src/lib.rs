//! Copy-on-write branching for SQLite, built for AI agents and RL environments.
//!
//! pando is pre-alpha. The only public part so far is [`io`], the disk
//! interface that the simulation tests plug into.

#![forbid(unsafe_code)]

pub mod io;
