//! Every disk operation pando makes goes through the traits in this module.
//!
//! The real implementation, [`Dir`], uses files in one directory. Tests use
//! a simulated disk instead (the `pando-sim` crate), which can lose writes
//! that were not synced, tear writes in half and fail operations, all from
//! a seed, so any failure replays exactly.
//!
//! The rules a caller can rely on, on a real disk and in the simulation:
//!
//! - A write is durable only after a later [`File::sync`] on the same file
//!   returns `Ok`.
//! - If `sync` fails, the writes since the last successful `sync` may be lost,
//!   even if a later `sync` succeeds. Reads may still show them until a
//!   crash.
//! - A write that is not durable may survive a crash in full, in part or
//!   not at all.
//! - Creating or removing a file is durable at once. (A real disk needs a
//!   directory sync for that; pando does not rely on it yet.)

use std::fs::{self, OpenOptions};
use std::io;
use std::path::PathBuf;

/// A set of named files, such as one directory.
pub trait Storage {
    /// An open file.
    type File: File;

    /// Opens the file `name`, creating it empty first if `create` is true.
    ///
    /// # Errors
    ///
    /// Fails if `name` is not a valid file name, if the file does not exist
    /// and `create` is false, or on an IO error.
    fn open(&self, name: &str, create: bool) -> io::Result<Self::File>;

    /// Removes the file `name`.
    ///
    /// # Errors
    ///
    /// Fails if `name` is not a valid file name, if the file does not exist,
    /// or on an IO error.
    fn remove(&self, name: &str) -> io::Result<()>;
}

/// An open file, read and written at explicit offsets.
#[expect(
    clippy::len_without_is_empty,
    reason = "the length is an IO call that can fail; callers compare it themselves"
)]
pub trait File {
    /// Fills `buf` with the bytes at `offset`.
    ///
    /// # Errors
    ///
    /// Fails with [`io::ErrorKind::UnexpectedEof`] if the file ends first, or
    /// on an IO error.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;

    /// Writes all of `buf` at `offset`, growing the file if needed.
    ///
    /// # Errors
    ///
    /// Fails on an IO error. Part of the data may have been written.
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;

    /// Makes every earlier write to this file durable.
    ///
    /// # Errors
    ///
    /// Fails on an IO error. The writes since the last successful sync may
    /// then be lost.
    fn sync(&self) -> io::Result<()>;

    /// The file length in bytes.
    ///
    /// # Errors
    ///
    /// Fails on an IO error.
    fn len(&self) -> io::Result<u64>;

    /// Cuts the file to `len` bytes, or grows it with zeros.
    ///
    /// # Errors
    ///
    /// Fails on an IO error.
    fn set_len(&self, len: u64) -> io::Result<()>;
}

/// Checks that `name` is a plain file name, so it cannot point outside the
/// storage: not empty, not `.` or `..`, and without path separators.
///
/// # Errors
///
/// Fails with [`io::ErrorKind::InvalidInput`] otherwise.
pub fn check_name(name: &str) -> io::Result<()> {
    let bad =
        name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0', ':']);
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid file name {name:?}"),
        ));
    }
    Ok(())
}

/// Real files in one directory.
#[derive(Debug, Clone)]
pub struct Dir {
    root: PathBuf,
}

impl Dir {
    /// Uses the directory `root`, which must exist.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path(&self, name: &str) -> io::Result<PathBuf> {
        check_name(name)?;
        Ok(self.root.join(name))
    }
}

impl Storage for Dir {
    type File = fs::File;

    fn open(&self, name: &str, create: bool) -> io::Result<fs::File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .open(self.path(name)?)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.path(name)?)
    }
}

impl File for fs::File {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_exact_at(self, buf, offset)
        }
        #[cfg(windows)]
        {
            read_all_at(buf, offset, |part, at| {
                std::os::windows::fs::FileExt::seek_read(self, part, at)
            })
        }
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_all_at(self, buf, offset)
        }
        #[cfg(windows)]
        {
            write_all_at(buf, offset, |part, at| {
                std::os::windows::fs::FileExt::seek_write(self, part, at)
            })
        }
    }

    fn sync(&self) -> io::Result<()> {
        self.sync_data()
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        fs::File::set_len(self, len)
    }
}

// Windows has no call that reads or writes a whole buffer at an offset, only
// calls that may do part of it. These loops repeat the call until it is done.
// Tests build them on every OS, so the loops are tested on Linux too.

/// Fills `buf` from `offset`, calling `read` until it is full. Retries when
/// `read` is interrupted, and fails with `UnexpectedEof` if it returns 0.
#[cfg(any(windows, test))]
fn read_all_at(
    mut buf: &mut [u8],
    mut offset: u64,
    mut read: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
) -> io::Result<()> {
    while !buf.is_empty() {
        match read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes all of `buf` at `offset`, calling `write` until it is done.
/// Retries when `write` is interrupted, and fails with `WriteZero` if it
/// returns 0.
#[cfg(any(windows, test))]
fn write_all_at(
    mut buf: &[u8],
    mut offset: u64,
    mut write: impl FnMut(&[u8], u64) -> io::Result<usize>,
) -> io::Result<()> {
    while !buf.is_empty() {
        match write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake disk call: fails with `first` once if given, then does at most
    /// 4 bytes at a time. Records every offset it is called with.
    struct Fake {
        first: Option<io::ErrorKind>,
        offsets: Vec<u64>,
    }

    impl Fake {
        fn new(first: Option<io::ErrorKind>) -> Self {
            Self {
                first,
                offsets: Vec::new(),
            }
        }

        fn call(&mut self, len: usize, offset: u64) -> io::Result<usize> {
            self.offsets.push(offset);
            match self.first.take() {
                Some(kind) => Err(kind.into()),
                None => Ok(len.min(4)),
            }
        }
    }

    const DATA: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

    fn at(offset: u64) -> usize {
        usize::try_from(offset).unwrap()
    }

    #[test]
    fn read_repeats_short_reads_and_retries_interrupts() {
        let mut fake = Fake::new(Some(io::ErrorKind::Interrupted));
        let mut buf = [0; 7];
        read_all_at(&mut buf, 2, |part, offset| {
            let n = fake.call(part.len(), offset)?;
            part[..n].copy_from_slice(&DATA[at(offset)..at(offset) + n]);
            Ok(n)
        })
        .unwrap();
        assert_eq!(buf, [2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(fake.offsets, [2, 2, 6]);
    }

    #[test]
    fn write_repeats_short_writes_and_retries_interrupts() {
        let mut fake = Fake::new(Some(io::ErrorKind::Interrupted));
        let mut disk = [0; 12];
        write_all_at(&DATA[..7], 2, |part, offset| {
            let n = fake.call(part.len(), offset)?;
            disk[at(offset)..at(offset) + n].copy_from_slice(&part[..n]);
            Ok(n)
        })
        .unwrap();
        assert_eq!(disk, [0, 0, 0, 1, 2, 3, 4, 5, 6, 0, 0, 0]);
        assert_eq!(fake.offsets, [2, 2, 6]);
    }

    #[test]
    fn other_errors_and_zero_stop_the_loop() {
        let denied = Some(io::ErrorKind::PermissionDenied);
        let mut fake = Fake::new(denied);
        let error = read_all_at(&mut [0; 3], 0, |part, at| fake.call(part.len(), at));
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let mut fake = Fake::new(denied);
        let error = write_all_at(&[0; 3], 0, |part, at| fake.call(part.len(), at));
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        let error = read_all_at(&mut [0; 3], 0, |_, _| Ok(0));
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let error = write_all_at(&[0; 3], 0, |_, _| Ok(0));
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::WriteZero);
        assert!(read_all_at(&mut [], 0, |_, _| Ok(0)).is_ok());
        assert!(write_all_at(&[], 0, |_, _| Ok(0)).is_ok());
    }
}
