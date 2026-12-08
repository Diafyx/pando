// The benchmarks for Linux. `../io.rs` explains what they measure.

use std::env;
use std::fs;
use std::hint::black_box;

use gungraun::prelude::*;
use pando::io::{Dir, File as _, Storage as _};

/// The folder the benchmarks put their files in, relative to the working
/// folder that [`fresh_dir`] sets. The measured code sees only this short
/// relative path, so its count does not depend on where the target folder is.
const BENCH_DIR: &str = "bench";

/// A fresh, empty directory for one benchmark, in the target folder's `tmp`.
///
/// The teardown functions delete it again. That matters: deleting a folder
/// left over from an earlier run uses the heap, and a different heap state
/// changes the instruction count of the measured code.
fn fresh_dir() -> Dir {
    env::set_current_dir(env!("CARGO_TARGET_TMPDIR")).expect("enter the target tmp folder");
    let _ = fs::remove_dir_all(BENCH_DIR);
    fs::create_dir_all(BENCH_DIR).expect("create the benchmark directory");
    Dir::new(BENCH_DIR)
}

/// Deletes the benchmark directory after a benchmark that returns a file.
fn remove_after_file(file: fs::File) {
    drop(file);
    fs::remove_dir_all(BENCH_DIR).expect("delete the benchmark directory");
}

/// Deletes the benchmark directory after a benchmark that returns a buffer.
fn remove_after_buf(buf: Vec<u8>) {
    drop(buf);
    fs::remove_dir_all(BENCH_DIR).expect("delete the benchmark directory");
}

/// An open, empty file and a buffer of `size` bytes to write into it.
fn empty_file(size: usize) -> (fs::File, Vec<u8>) {
    let file = fresh_dir().open("data", true).expect("open the file");
    (file, vec![0xA5; size])
}

/// An open file holding `size` bytes, and a buffer to read them into.
fn full_file(size: usize) -> (fs::File, Vec<u8>) {
    let file = fresh_dir().open("data", true).expect("open the file");
    file.write_all_at(&vec![0xA5; size], 0).expect("fill the file");
    (file, vec![0; size])
}

/// An open file with 4 KiB written but not yet synced.
fn unsynced_file() -> fs::File {
    let (file, data) = empty_file(4096);
    file.write_all_at(&data, 0).expect("write the file");
    file
}

// Sizes: a small write, one 4 KiB page, and a large write.
#[library_benchmark]
#[benches::size(args = [64, 4096, 65536], setup = empty_file, teardown = remove_after_file)]
fn write((file, data): (fs::File, Vec<u8>)) -> fs::File {
    file.write_all_at(black_box(&data), 0).expect("write");
    file
}

#[library_benchmark]
#[benches::size(args = [64, 4096, 65536], setup = full_file, teardown = remove_after_buf)]
fn read((file, mut buf): (fs::File, Vec<u8>)) -> Vec<u8> {
    file.read_exact_at(black_box(&mut buf), 0).expect("read");
    buf
}

#[library_benchmark]
#[bench::after_write(setup = unsynced_file, teardown = remove_after_file)]
fn sync(file: fs::File) -> fs::File {
    file.sync().expect("sync");
    file
}

#[library_benchmark]
#[bench::create(setup = fresh_dir, teardown = remove_after_file)]
fn open(dir: Dir) -> fs::File {
    dir.open(black_box("data"), true).expect("open")
}

library_benchmark_group!(name = file_layer, benchmarks = [write, read, sync, open]);

main!(library_benchmark_groups = file_layer);
