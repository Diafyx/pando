//! Benchmarks for the real file layer, `pando::io::Dir`.
//!
//! Gungraun runs each benchmark once under Valgrind and counts CPU
//! instructions. The setup functions are not counted. Time spent inside the
//! operating system (for example the disk flush in `sync`) is not counted
//! either: only the instructions pando and the standard library run.

#![cfg_attr(
    target_os = "linux",
    expect(
        missing_docs,
        reason = "the Gungraun macros generate modules without docs"
    )
)]

// Valgrind runs only on Linux, so the benchmarks do too.
#[cfg(target_os = "linux")]
include!("io/linux.rs");

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("The benchmarks need Valgrind, which runs only on Linux.");
}
