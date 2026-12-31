//! Decodes any input up to 4096 bytes as a superblock. If it decodes, it
//! must encode back to the same bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use pando::store::crc::crc32c;
use pando::store::format::{Block, decode_superblock, encode_superblock};

fuzz_target!(|data: &[u8]| {
    let Some(mut b) = block(data) else { return };
    check(&b);
    // Random bytes almost never carry a valid checksum, so try again with
    // the checksum fixed, to reach the checks after it.
    let crc = crc32c(&b[..4092]);
    b[4092..].copy_from_slice(&crc.to_le_bytes());
    check(&b);
});

fn check(b: &Block) {
    if let Ok(sb) = decode_superblock(b) {
        assert_eq!(&encode_superblock(&sb), b);
    }
}

/// The input padded with zeros to a block, or `None` if it is too long.
fn block(data: &[u8]) -> Option<Block> {
    let mut b = [0; 4096];
    b.get_mut(..data.len())?.copy_from_slice(data);
    Some(b)
}
