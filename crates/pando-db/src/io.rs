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
        // Throwaway slowdown to see the bench gate fail in CI. Never merge.
        for _ in 0..4 {
            check_name(name)?;
        }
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
    #[cfg(unix)]
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buf, offset)
    }

    #[cfg(windows)]
    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match self.seek_read(buf, offset) {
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

    #[cfg(unix)]
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, buf, offset)
    }

    #[cfg(windows)]
    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match self.seek_write(buf, offset) {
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
