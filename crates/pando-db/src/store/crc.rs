//! CRC-32C (Castagnoli), the checksum of every slot in the container file.
//!
//! This is the CRC that iSCSI (RFC 3720), ext4 and Btrfs use: reflected
//! polynomial `0x82F63B78`, initial value and final XOR `0xFFFFFFFF`. The
//! check value of the ASCII bytes `123456789` is `0xE3069283`.
//!
//! The code is plain table-driven Rust ("slicing by 8": eight 256-entry
//! tables, eight input bytes per step), so it needs no dependency and no
//! unsafe code. The tables are built at compile time.

/// The CRC-32C polynomial, bit-reflected.
const POLY: u32 = 0x82F6_3B78;

/// `TABLES[0]` is the classic one-byte table. `TABLES[k][i]` is the CRC
/// state after byte `i` is followed by `k` zero bytes, so eight bytes can be
/// folded in at once.
const TABLES: [[u32; 256]; 8] = tables();

const fn tables() -> [[u32; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut i: u32 = 0;
    while i < 256 {
        let mut crc = i;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        tables[0][i as usize] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = tables[k - 1][i];
            tables[k][i] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
}

/// The CRC-32C of `data`.
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    let t = &TABLES;
    let mut crc = !0u32;
    let (words, rest) = data.as_chunks::<8>();
    for word in words {
        // Fold the CRC into the first four bytes, then look up all eight:
        // byte `k` is followed by `7 - k` more bytes of this word.
        let mut word = *word;
        let low = crc ^ u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        word[..4].copy_from_slice(&low.to_le_bytes());
        crc = word
            .iter()
            .zip(t.iter().rev())
            .fold(0, |acc, (&byte, table)| acc ^ table[usize::from(byte)]);
    }
    for &byte in rest {
        crc = (crc >> 8) ^ t[0][usize::from(crc.to_le_bytes()[0] ^ byte)];
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The CRC one bit at a time, straight from the definition, to check
    /// the tables against.
    fn bitwise(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ POLY
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// The tables are built at compile time. Building them again at run
    /// time lets coverage see that code, and checks a few known entries.
    #[test]
    fn tables_build_the_same_at_run_time() {
        let t = tables();
        assert_eq!(t, TABLES);
        assert_eq!(t[0][0], 0);
        assert_eq!(t[0][1], 0xF26B_8303);
        assert_eq!(t[0][128], POLY);
    }

    #[test]
    fn check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    /// RFC 3720 appendix B.4. The RFC prints each CRC as the bytes sent on
    /// the wire, lowest byte first, so `aa 36 91 8a` is `0x8A9136AA`.
    #[test]
    fn rfc_3720_vectors() {
        assert_eq!(crc32c(&[0x00; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFF; 32]), 0x62A8_AB43);
        let up: Vec<u8> = (0..32).collect();
        assert_eq!(crc32c(&up), 0x46DD_794E);
        let down: Vec<u8> = (0..32).rev().collect();
        assert_eq!(crc32c(&down), 0x113F_DB5C);
        // An iSCSI read command PDU.
        let pdu: [u8; 48] = [
            0x01, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x14,
            0x00, 0x00, 0x00, 0x18, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(crc32c(&pdu), 0xD996_3A56);
    }

    #[test]
    fn every_length_and_offset_matches_the_bitwise_crc() {
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) ^ 0x5A).collect();
        for start in 0..8 {
            for end in start..data.len() {
                assert_eq!(crc32c(&data[start..end]), bitwise(&data[start..end]));
            }
        }
    }

    proptest! {
        #[test]
        fn matches_the_bitwise_crc(data in prop::collection::vec(any::<u8>(), 0..5000)) {
            prop_assert_eq!(crc32c(&data), bitwise(&data));
        }
    }
}
