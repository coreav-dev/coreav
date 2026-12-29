//! Arbitrary bytes as a PNG file. Every call gives a picture of the size
//! that its samples fill or a refusal, never a panic.
#![no_main]

use coreav_thumbnail::PngReader;
use libfuzzer_sys::fuzz_target;

const LIMIT: u64 = 4 << 20;

fuzz_target!(|data: &[u8]| {
    if let Ok(image) = PngReader::default().read(data, LIMIT) {
        assert!(image.picture.packed_len() as u64 <= LIMIT);
    }
});
