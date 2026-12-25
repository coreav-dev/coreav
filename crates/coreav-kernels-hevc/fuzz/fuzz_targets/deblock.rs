#![no_main]

use coreav_kernels_hevc::{
    BitDepth, BoundaryStrength, EdgeAxis, EdgeSegment, deblock_chroma, deblock_chroma_run,
    deblock_chroma_run_scalar, deblock_chroma_scalar, deblock_luma_run, deblock_luma_run_scalar,
    deblock_luma_scalar, deblock_luma_with_strength,
};

fn runs(data: &[u8]) {
    let Some((&[flags, count, padding, short], data)) = data.split_first_chunk() else {
        return;
    };
    let depth = BitDepth::new(if flags & 1 == 0 { 8 } else { 10 }).unwrap();
    let axis = if flags & 2 == 0 {
        EdgeAxis::Vertical
    } else {
        EdgeAxis::Horizontal
    };
    let count = usize::from(count % 18);
    let Some((parameters, data)) = data.split_at_checked(count * 4) else {
        return;
    };
    let mut luma = Vec::new();
    let mut chroma = Vec::new();
    for value in parameters.chunks_exact(4) {
        let qp = i32::from(value[0] % 52);
        let offsets = [i32::from(value[1] % 13) - 6, i32::from(value[2] % 13) - 6];
        let protected = [value[3] & 4 != 0, value[3] & 8 != 0];
        let strength = match value[3] % 4 {
            0 => {
                luma.push(EdgeSegment::SKIP);
                chroma.push(EdgeSegment::SKIP);
                continue;
            }
            1 => BoundaryStrength::Zero,
            2 => BoundaryStrength::One,
            _ => BoundaryStrength::Two,
        };
        luma.push(EdgeSegment::luma(depth, qp, offsets, strength, protected).unwrap());
        chroma.push(EdgeSegment::chroma(depth, qp, offsets[1], protected).unwrap());
    }
    for (taps, segments) in [(8, luma), (4, chroma)] {
        let (lines, width) = match axis {
            EdgeAxis::Vertical => (4, (count * 8).saturating_sub(8 - taps)),
            EdgeAxis::Horizontal => (taps, count * 4),
        };
        let stride = width + usize::from(padding % 9);
        let length = ((lines - 1) * stride + width).saturating_sub(usize::from(short % 64 == 0));
        let mut vector: Vec<_> = data
            .chunks_exact(2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .map(|value| {
                if flags & 4 == 0 {
                    value & depth.max_sample()
                } else {
                    value
                }
            })
            .chain(std::iter::repeat(u16::from(flags)))
            .take(length)
            .collect();
        let mut scalar = vector.clone();
        let mut bytes: Option<Vec<u8>> = (depth.bits() == 8)
            .then(|| vector.iter().map(|&value| value.try_into().ok()).collect())
            .flatten();
        let (actual, expected) = if taps == 8 {
            (
                deblock_luma_run(depth, &mut vector, stride, axis, &segments),
                deblock_luma_run_scalar(depth, &mut scalar, stride, axis, &segments),
            )
        } else {
            (
                deblock_chroma_run(depth, &mut vector, stride, axis, &segments)
                    .map(|changed| [0, 0, changed]),
                deblock_chroma_run_scalar(depth, &mut scalar, stride, axis, &segments)
                    .map(|changed| [0, 0, changed]),
            )
        };
        assert_eq!(actual, expected);
        if expected.is_ok() {
            assert_eq!(vector, scalar);
        }
        if let Some(bytes) = &mut bytes {
            let actual = if taps == 8 {
                deblock_luma_run(depth, bytes, stride, axis, &segments)
            } else {
                deblock_chroma_run(depth, bytes, stride, axis, &segments)
                    .map(|changed| [0, 0, changed])
            };
            assert_eq!(actual, expected);
            assert!(
                scalar
                    .iter()
                    .copied()
                    .eq(bytes.iter().map(|&value| u16::from(value)))
            );
        }
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    runs(data);
    let Some(parameters) = data.get(..6) else {
        return;
    };
    let flags = parameters[0];
    let depth = BitDepth::new(if flags & 1 == 0 { 8 } else { 10 }).unwrap();
    let qp = i32::from(parameters[1] as i8);
    let offsets = [
        i32::from(parameters[2] as i8) % 8,
        i32::from(parameters[3] as i8) % 8,
    ];
    let strength = match parameters[4] % 3 {
        0 => BoundaryStrength::Zero,
        1 => BoundaryStrength::One,
        _ => BoundaryStrength::Two,
    };
    let protected = [parameters[5] & 1 != 0, parameters[5] & 2 != 0];
    let mut edge = [[0; 8]; 4];
    for (sample, bytes) in edge.iter_mut().flatten().zip(data[6..].chunks_exact(2)) {
        let value = u16::from_le_bytes([bytes[0], bytes[1]]);
        *sample = if flags & 2 == 0 {
            value & depth.max_sample()
        } else {
            value
        };
    }
    assert_eq!(
        deblock_luma_with_strength(depth, edge, qp, offsets, strength, protected),
        deblock_luma_scalar(depth, edge, qp, offsets, strength, protected)
    );
    let chroma = edge.map(|row| [row[2], row[3], row[4], row[5]]);
    assert_eq!(
        deblock_chroma(depth, chroma, qp, offsets[1], protected),
        deblock_chroma_scalar(depth, chroma, qp, offsets[1], protected)
    );
});
