//! Tests of the harness itself: it passes correct code, catches the toy
//! bug, replays a seed exactly, and gives the same result on every platform.

use std::io;

use pando::io::{File, Storage};
use pando_sim::disk::SimFile;
use pando_sim::toy::{Careful, Careless, Store};
use pando_sim::{Faults, Rng, SimDisk, run};

#[test]
fn careful_store_passes_every_seed() {
    for seed in 0..300 {
        run::<Careful>(seed).unwrap();
    }
}

#[test]
fn careless_store_is_caught_and_replays() {
    let failure = (0..300)
        .find_map(|seed| run::<Careless>(seed).err())
        .expect("the harness must catch the careless store");
    let seed: u64 = failure
        .strip_prefix("seed ")
        .and_then(|rest| rest.split(',').next())
        .and_then(|seed| seed.parse().ok())
        .unwrap();
    assert_eq!(run::<Careless>(seed).unwrap_err(), failure);
}

/// The digests of the first seeds. CI runs this on Linux, macOS and
/// Windows, so a match on all three shows that a seed gives the same result
/// everywhere. A change to the simulation changes this value on purpose:
/// update it in the same pull request.
#[test]
fn same_result_on_every_platform() {
    let mut all = 0_u64;
    for seed in 0..50 {
        all = all.rotate_left(5) ^ run::<Careful>(seed).unwrap();
    }
    assert_eq!(all, 0xD45C_AF9A_FB49_D12E, "digest of seeds 0..50 changed");
}

/// Saves without syncing, so a crash after a save that returned `Ok` can
/// lose the number.
struct NoSync {
    file: SimFile,
    value: u64,
}

impl Store for NoSync {
    fn recover(disk: &SimDisk) -> io::Result<Self> {
        let file = disk.open("nosync", true)?;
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
        self.value = value;
        Ok(())
    }
}

/// Never recovers.
struct Unrecoverable;

impl Store for Unrecoverable {
    fn recover(_: &SimDisk) -> io::Result<Self> {
        Err(io::Error::other("cannot recover"))
    }

    fn value(&self) -> u64 {
        0
    }

    fn save(&mut self, _: u64) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn reports_lost_saves_and_failed_recovery() {
    let lost = (0..50)
        .find_map(|seed| run::<NoSync>(seed).err())
        .expect("a store that never syncs must lose a save");
    assert!(lost.contains("recovered"), "{lost}");
    assert_eq!(
        run::<Unrecoverable>(3).unwrap_err(),
        "seed 3, step 0: recovery failed 100 times, last error: cannot recover"
    );
    assert_eq!(Unrecoverable.value(), 0);
    Unrecoverable.save(1).unwrap();
}

fn quiet_disk() -> SimDisk {
    SimDisk::new(Rng::new(1), Faults::default())
}

#[test]
fn files_behave_like_files_without_faults() {
    let disk = quiet_disk();
    assert_eq!(
        disk.open("a", false).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        disk.open("../a", true).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let file = disk.open("a", true).unwrap();
    disk.open("a", false).unwrap();
    file.write_all_at(b"hello", 2).unwrap();
    assert_eq!(file.len().unwrap(), 7);
    let mut buf = [9; 7];
    file.read_exact_at(&mut buf, 0).unwrap();
    assert_eq!(&buf, b"\0\0hello");
    assert_eq!(
        file.read_exact_at(&mut buf, 1).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    file.set_len(3).unwrap();
    assert_eq!(file.len().unwrap(), 3);
    disk.remove("a").unwrap();
    assert_eq!(
        disk.remove("a").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(file.len().unwrap_err().kind(), io::ErrorKind::NotFound);
}

#[test]
fn crash_keeps_synced_data_and_drops_the_rest() {
    let disk = quiet_disk();
    let file = disk.open("a", true).unwrap();
    file.write_all_at(b"durable", 0).unwrap();
    file.set_len(10).unwrap();
    file.sync().unwrap();
    let before = disk.digest();
    disk.crash();
    assert_eq!(disk.digest(), before);
    // Unsynced changes may or may not survive, but synced data always does.
    for round in 0..20 {
        file.write_all_at(b"XXXXXXX", 0).unwrap();
        file.set_len(4 + round).unwrap();
        disk.crash();
        let mut buf = [0; 4];
        file.read_exact_at(&mut buf, 0).unwrap();
        assert!(&buf == b"dura" || buf.contains(&b'X'));
    }
}

#[test]
fn armed_crash_fails_that_operation() {
    let disk = quiet_disk();
    let file = disk.open("a", true).unwrap();
    disk.arm_crash(2);
    file.write_all_at(b"x", 0).unwrap();
    assert!(file.sync().is_err());
    assert_eq!(
        file.len().unwrap(),
        0,
        "unsynced write is gone after the crash"
    );
    disk.arm_crash(1);
    disk.disarm_crash();
    file.sync().unwrap();
}

#[test]
fn lost_sync_never_becomes_durable() {
    let faults = Faults {
        lost_sync: 1000,
        ..Faults::default()
    };
    let disk = SimDisk::new(Rng::new(1), faults);
    let file = disk.open("a", true).unwrap();
    file.write_all_at(b"lost", 0).unwrap();
    assert!(file.sync().is_err());
    assert_eq!(file.len().unwrap(), 4, "reads still see the write");
    disk.crash();
    assert_eq!(
        file.len().unwrap(),
        0,
        "but the crash shows it was never durable"
    );
}

#[test]
fn io_errors_and_partial_writes() {
    let faults = Faults {
        io_error: 1000,
        ..Faults::default()
    };
    let disk = SimDisk::new(Rng::new(1), faults);
    assert!(disk.open("a", true).is_err());
    assert!(disk.remove("a").is_err());
    let mut rng = Rng::new(3);
    assert_ne!(Faults::random(&mut rng), Faults::random(&mut rng));
}
