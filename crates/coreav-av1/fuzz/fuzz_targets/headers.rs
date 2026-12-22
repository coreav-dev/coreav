//! Arbitrary bytes as a stream of temporal units through the OBU reader,
//! with the sequence header and reference state carried from unit to unit,
//! traced on every other run. The result is OBUs or errors, never a panic
//! or an unbounded allocation; every OBU read takes at least one byte and
//! no more than the unit holds, and every frame header is within the limits.
//!
//! The first byte turns tracing on when odd; then each unit is a 2-byte
//! little-endian length and that many bytes.
#![no_main]

use coreav_av1::{Limits, Obu, Parser};
use libfuzzer_sys::fuzz_target;

const LIMITS: Limits = Limits {
    max_width: 512,
    max_height: 512,
    max_pixels: 512 * 512,
};

fuzz_target!(|data: &[u8]| {
    let Some((&flags, mut rest)) = data.split_first() else {
        return;
    };
    let mut parser = Parser::new(LIMITS);
    parser.set_trace(flags & 1 == 1);
    while let Some((len, after)) = rest.split_first_chunk::<2>() {
        let len = usize::from(u16::from_le_bytes(*len)).min(after.len());
        let (mut unit, after) = after.split_at(len);
        rest = after;
        while !unit.is_empty() {
            let Ok((obu, used)) = parser.read_obu(unit) else {
                break;
            };
            assert!(used > 0 && used <= unit.len());
            if let Obu::FrameHeader { shown } | Obu::TileGroup { shown, .. } = obu {
                if let Some(f) = shown {
                    assert!(f.width <= 512 && f.height <= 512);
                }
            }
            if let Some(h) = parser.frame_header() {
                assert!(h.size.upscaled_width <= 512 && h.size.frame_height <= 512);
            }
            unit = &unit[used..];
        }
    }
});
