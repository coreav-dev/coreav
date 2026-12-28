//! Arbitrary bytes as x264's Matroska output, whole and in arbitrary chunks:
//! both give the same units and the same verdict, never a panic, and an
//! element over the size limit is refused.
#![no_main]

use coreav_transcode::x264mkv::Reader;
use libfuzzer_sys::fuzz_target;

fn read(stream: &[u8], max_bytes: usize, seed: Option<u8>) -> (Vec<u8>, bool) {
    let mut reader = Reader::new(max_bytes);
    let mut out = Vec::new();
    let mut state = seed.map(|seed| u32::from(seed) | 1);
    let mut rest = stream;
    while !rest.is_empty() {
        let size = match &mut state {
            None => rest.len(),
            Some(state) => {
                *state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                1 + (*state >> 16) as usize % 64
            }
        };
        let (chunk, tail) = rest.split_at(size.min(rest.len()));
        if reader.push(chunk, &mut out).is_err() {
            return (out, false);
        }
        rest = tail;
    }
    (out, reader.finish().is_ok())
}

fuzz_target!(|data: &[u8]| {
    let [limit, seed, stream @ ..] = data else {
        return;
    };
    let max_bytes = usize::from(*limit) * 16;
    let whole = read(stream, max_bytes, None);
    assert_eq!(whole, read(stream, max_bytes, Some(*seed)));
    // A unit's start code replaces a length of at least one byte.
    assert!(whole.0.len() <= stream.len() * 4);
});
