//! Two toy stores that each keep one number, to test the harness itself.
//!
//! [`Careful`] follows the [`pando::io`] rules and must pass every seed.
//! [`Careless`] overwrites its number in place with no checksum, so a torn
//! write leaves a mix of old and new bytes. The harness must catch that.

use std::io;

use pando::io::{File, Storage};

use crate::disk::{Fnv, SimDisk, SimFile};

const FILE: &str = "toy";

/// A store of one number. 0 means none was saved yet.
pub trait Store: Sized {
    /// Opens the store after a start or a crash, and reads the saved number.
    ///
    /// # Errors
    ///
    /// Fails on an IO error.
    fn recover(disk: &SimDisk) -> io::Result<Self>;

    /// The number read by [`Store::recover`] or saved by the last
    /// successful [`Store::save`].
    fn value(&self) -> u64;

    /// Saves `value` durably. Once this returns `Ok`, a crash must not lose
    /// it. After an error, the caller must recover before saving again.
    ///
    /// # Errors
    ///
    /// Fails on an IO error.
    fn save(&mut self, value: u64) -> io::Result<()>;
}

/// Two slots of `sequence, value, checksum`, written in turn. A torn write
/// can only break the slot being written, and recovery skips a slot whose
/// checksum does not match.
#[derive(Debug)]
pub struct Careful {
    file: SimFile,
    sequence: u64,
    value: u64,
}

const SLOT: u64 = 24;

impl Careful {
    fn checksum(sequence: u64, value: u64) -> u64 {
        let mut hash = Fnv::new();
        hash.add(&sequence.to_le_bytes());
        hash.add(&value.to_le_bytes());
        hash.finish()
    }

    /// The slot at `offset`, if it holds a valid record.
    fn read_slot(file: &SimFile, offset: u64, len: u64) -> io::Result<Option<(u64, u64)>> {
        if offset + SLOT > len {
            return Ok(None);
        }
        let mut buf = [0; 24];
        file.read_exact_at(&mut buf, offset)?;
        let word = |i: usize| u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
        let (sequence, value, checksum) = (word(0), word(1), word(2));
        Ok((checksum == Self::checksum(sequence, value)).then_some((sequence, value)))
    }
}

impl Store for Careful {
    fn recover(disk: &SimDisk) -> io::Result<Self> {
        let file = disk.open(FILE, true)?;
        let len = file.len()?;
        let best = [0, SLOT]
            .into_iter()
            .map(|offset| Self::read_slot(&file, offset, len))
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .max();
        let (sequence, value) = best.unwrap_or((0, 0));
        Ok(Self {
            file,
            sequence,
            value,
        })
    }

    fn value(&self) -> u64 {
        self.value
    }

    fn save(&mut self, value: u64) -> io::Result<()> {
        let sequence = self.sequence + 1;
        let mut record = Vec::with_capacity(24);
        for word in [sequence, value, Self::checksum(sequence, value)] {
            record.extend_from_slice(&word.to_le_bytes());
        }
        self.file.write_all_at(&record, (sequence % 2) * SLOT)?;
        self.file.sync()?;
        self.sequence = sequence;
        self.value = value;
        Ok(())
    }
}

/// The deliberate bug: one slot, overwritten in place, with no checksum.
#[derive(Debug)]
pub struct Careless {
    file: SimFile,
    value: u64,
}

impl Store for Careless {
    fn recover(disk: &SimDisk) -> io::Result<Self> {
        let file = disk.open(FILE, true)?;
        let mut buf = [0; 8];
        let value = if file.len()? >= 8 {
            file.read_exact_at(&mut buf, 0)?;
            u64::from_le_bytes(buf)
        } else {
            0
        };
        Ok(Self { file, value })
    }

    fn value(&self) -> u64 {
        self.value
    }

    fn save(&mut self, value: u64) -> io::Result<()> {
        self.file.write_all_at(&value.to_le_bytes(), 0)?;
        self.file.sync()?;
        self.value = value;
        Ok(())
    }
}
