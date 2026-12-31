//! Decodes any input up to 4096 bytes as a map node. If it decodes, it
//! must encode back to the same bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use pando::store::format::{decode_map_node, encode_map_node};

fuzz_target!(|data: &[u8]| {
    let mut b = [0; 4096];
    let Some(head) = b.get_mut(..data.len()) else {
        return;
    };
    head.copy_from_slice(data);
    if let Ok(node) = decode_map_node(&b) {
        assert_eq!(encode_map_node(&node), b);
    }
});
