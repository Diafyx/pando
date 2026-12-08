//! The real-file implementation of `pando::io`.

use std::fs;
use std::io;
use std::path::PathBuf;

use pando::io::{Dir, File, Storage, check_name};

/// A fresh directory under the target folder, so tests never write
/// outside the build tree.
fn temp_dir(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn real_files_round_trip() {
    let dir = Dir::new(temp_dir("real_files_round_trip"));
    assert_eq!(
        dir.open("a", false).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let file = dir.open("a", true).unwrap();
    file.write_all_at(b"hello", 3).unwrap();
    file.sync().unwrap();
    assert_eq!(File::len(&file).unwrap(), 8);
    let mut buf = [1; 8];
    file.read_exact_at(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"\0\0\0hello");
    let mut past_end = [0; 4];
    assert_eq!(
        file.read_exact_at(&mut past_end, 6).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    File::set_len(&file, 4).unwrap();
    assert_eq!(File::len(&file).unwrap(), 4);
    drop(file);
    dir.remove("a").unwrap();
    assert!(dir.remove("a").is_err());
}

#[test]
fn rejects_names_that_leave_the_directory() {
    let dir = Dir::new(temp_dir("rejects_names"));
    for bad in ["", ".", "..", "a/b", "a\\b", "c:x", "a\0"] {
        assert_eq!(
            dir.open(bad, true).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{bad:?}"
        );
        assert!(dir.remove(bad).is_err(), "{bad:?}");
    }
    check_name("pages-0001.db").unwrap();
}
