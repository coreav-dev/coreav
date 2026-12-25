//! Arbitrary bounded ISO input copied into MPEG-TS.
#![no_main]

use coreav_isobmff::{Limits, SliceSource};
use coreav_isobmff_write::ts_output::{Streams, copy};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let limits = Limits {
        max_sample_work: 1 << 16,
        ..Limits::default()
    };
    for audio in [None, Some(1), Some(0)] {
        let video = usize::from(audio == Some(0));
        let mut out = Vec::new();
        let copied = copy(SliceSource::new(data), Streams { video, audio, repeats_sets: video == 1 }, &limits, &mut out);
        assert_eq!(out.len() % 188, 0);
        assert!(out.chunks_exact(188).all(|packet| packet[0] == 0x47));
        if copied.is_ok() {
            assert!(!out.is_empty());
        }
    }
});
