//! Decodes any input up to 4096 bytes as a catalog node. If it decodes, it
//! must encode back to the same bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use pando::store::format::{decode_catalog_node, encode_catalog_node};

fuzz_target!(|data: &[u8]| {
    let mut b = [0; 4096];
    let Some(head) = b.get_mut(..data.len()) else {
        return;
    };
    head.copy_from_slice(data);
    if let Ok(node) = decode_catalog_node(&b) {
        let encoded = encode_catalog_node(&node).expect("a decoded node encodes");
        assert_eq!(encoded, b);
    }
});
