#![no_main]

use coreav_kernels_hevc::{BitDepth, SaoBand, SaoClass, SaoEdge, sao_sample};

fn bytes(samples: &[u16], depth: BitDepth) -> Option<Vec<u8>> {
    if depth.bits() != 8 {
        return None;
    }
    samples.iter().map(|&value| value.try_into().ok()).collect()
}

fn blocks(data: &[u8]) {
    let Some((&[flags, width, height, padding, position, a, b, c, d], data)) =
        data.split_first_chunk()
    else {
        return;
    };
    let depth = BitDepth::new(if flags & 1 == 0 { 8 } else { 10 }).unwrap();
    let maximum = (1i16 << (depth.bits() - 5)) - 1;
    let offsets = [a, b, c, d].map(|offset| i16::from(offset as i8) % (maximum + 1));
    let size @ [width, height] = [usize::from(width % 67), usize::from(height % 9)];
    let stride = width + 1 + usize::from(padding % 9);
    let neighbour = [1, stride, stride + 1, stride - 1][usize::from(flags >> 1 & 3)];
    let start = neighbour + usize::from(padding >> 4);
    let extent = height.saturating_sub(1) * stride + width;
    let mut source: Vec<_> = data
        .chunks_exact(2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
        .map(|value| {
            if flags & 8 == 0 {
                value & depth.max_sample()
            } else {
                value
            }
        })
        .chain(std::iter::repeat(u16::from(flags)))
        .take(start + extent + neighbour)
        .collect();
    if flags & 0x70 == 0 {
        source.pop();
    }
    let output = source[..extent.min(source.len())].to_vec();
    let (mut vector, mut scalar) = (output.clone(), output.clone());
    let edge = SaoEdge::new(depth, offsets).unwrap();
    let expected = edge.apply_rows_scalar(&source, start, neighbour, &mut scalar, stride, size);
    assert_eq!(
        edge.apply_rows(&source, start, neighbour, &mut vector, stride, size),
        expected
    );
    if expected.is_ok() {
        assert_eq!(vector, scalar);
    }
    let narrow = bytes(&source, depth).zip(bytes(&output, depth));
    if let Some((source, mut output)) = narrow {
        let actual = edge.apply_rows(&source, start, neighbour, &mut output, stride, size);
        assert_eq!(actual, expected);
        assert_eq!(Some(output), bytes(&scalar, depth));
    }
    let narrow = bytes(&output, depth);
    let (mut vector, mut scalar) = (output.clone(), output);
    let band = SaoBand::new(depth, offsets, position & 31).unwrap();
    let expected = band.apply_rows_scalar(&mut scalar, stride, size);
    assert_eq!(band.apply_rows(&mut vector, stride, size), expected);
    if expected.is_ok() {
        assert_eq!(vector, scalar);
    }
    if let Some(mut output) = narrow {
        assert_eq!(band.apply_rows(&mut output, stride, size), expected);
        assert_eq!(Some(output), bytes(&scalar, depth));
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    blocks(data);
    let Some((&flags, data)) = data.split_first() else {
        return;
    };
    let depth = BitDepth::new(if flags & 1 == 0 { 8 } else { 10 }).unwrap();
    let maximum = (1i16 << (depth.bits() - 5)) - 1;
    let Some(parameters) = data.get(..5) else {
        return;
    };
    let offsets: [i16; 4] =
        core::array::from_fn(|i| i16::from(parameters[i] as i8) % (maximum + 1));
    let position = parameters[4] & 31;
    let mut rows = [Vec::new(), Vec::new(), Vec::new()];
    for (i, sample) in data[5..].chunks_exact(2).take(387).enumerate() {
        rows[i % 3].push(u16::from_le_bytes([sample[0], sample[1]]) & depth.max_sample());
    }
    let len = rows.iter().map(Vec::len).min().unwrap();
    for row in &mut rows {
        row.truncate(len);
    }
    let mut output = rows[0].clone();
    let mut expected = output.clone();
    for (i, sample) in expected.iter_mut().enumerate() {
        let class = if flags & 2 == 0 {
            SaoClass::Band(position)
        } else {
            SaoClass::Edge([rows[1][i], rows[2][i]])
        };
        *sample = sao_sample(depth, *sample, offsets, class).unwrap();
    }
    let changed = if flags & 2 == 0 {
        SaoBand::new(depth, offsets, position)
            .unwrap()
            .apply(&mut output)
            .unwrap()
    } else {
        SaoEdge::new(depth, offsets)
            .unwrap()
            .apply(&rows[0], [&rows[1], &rows[2]], &mut output)
            .unwrap()
    };
    assert_eq!(output, expected);
    assert_eq!(
        changed,
        rows[0]
            .iter()
            .zip(&expected)
            .filter(|(a, b)| a != b)
            .count() as u64
    );
});
