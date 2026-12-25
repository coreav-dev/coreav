#![no_main]
use coreav_kernels_hevc::{
    BitDepth, Block, BlockMut, BlockSize, InverseTransform, Reconstruction, add_residual,
    inverse_residual, reconstruct_residual, reconstruct_residual_scalar,
};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let Some((header, body)) = data.split_first_chunk::<6>() else {
        return;
    };
    let n = 4 << (header[0] & 3);
    let size = BlockSize::new(n).unwrap();
    let depth = BitDepth::new(if header[0] & 4 == 0 { 8 } else { 10 }).unwrap();
    let transform = match (n, header[0] >> 3 & 3) {
        (4, 0) => InverseTransform::IntraLumaDst4,
        (4, 1) => InverseTransform::Skip,
        (_, 2) => InverseTransform::Bypass,
        _ => InverseTransform::Dct,
    };
    let qp = header[1] % (52 + 6 * (depth.bits() - 8));
    let stride = n + usize::from(header[2] & 3);
    let flat = header[3] & 1 == 0;
    let mut words = body
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]));
    let mut coefficients = vec![0i16; (n - 1) * stride + n];
    let limit = usize::from(header[4]) % (n * n) + 1;
    for index in 0..limit {
        coefficients[index / n * stride + index % n] = words.next().unwrap_or(0);
    }
    let scaling: Vec<u8> = (0..n * n)
        .map(|index| {
            if flat {
                16
            } else {
                body.get(index).copied().unwrap_or(16).max(1)
            }
        })
        .collect();
    let config = Reconstruction {
        depth,
        transform,
        qp,
    };
    let block = Block::new(&coefficients, stride, size).unwrap();
    let max = depth.max_sample();
    let mut prediction = vec![0u16; (n - 1) * stride + n];
    for (index, sample) in prediction.iter_mut().enumerate() {
        let value = body.get(index % body.len().max(1)).copied().unwrap_or(0);
        *sample = if header[5] & 1 == 0 {
            u16::from(value) & max
        } else {
            u16::from(value) << (header[5] >> 1 & 3)
        };
    }
    let mut residual = vec![0; n * n];
    let mut expected = prediction.clone();
    let reference = inverse_residual(
        config,
        block,
        &scaling,
        BlockMut::new(&mut residual, n, size).unwrap(),
    )
    .and_then(|()| {
        add_residual(
            depth,
            Block::new(&prediction, stride, size).unwrap(),
            Block::new(&residual, n, size).unwrap(),
            BlockMut::new(&mut expected, stride, size).unwrap(),
        )
    });
    for reconstruct in [reconstruct_residual, reconstruct_residual_scalar] {
        let mut samples = prediction.clone();
        let output = BlockMut::new(&mut samples, stride, size).unwrap();
        let factors = (!flat).then_some(&scaling[..]);
        assert_eq!(reconstruct(config, block, factors, output), reference);
        assert_eq!(samples, expected);
    }
    let bytes = |samples: &[u16]| -> Option<Vec<u8>> {
        samples.iter().map(|&value| value.try_into().ok()).collect()
    };
    let Some(prediction) = bytes(&prediction).filter(|_| depth.bits() == 8) else {
        return;
    };
    for reconstruct in [reconstruct_residual, reconstruct_residual_scalar] {
        let mut samples = prediction.clone();
        let output = BlockMut::new(&mut samples, stride, size).unwrap();
        let factors = (!flat).then_some(&scaling[..]);
        assert_eq!(reconstruct(config, block, factors, output), reference);
        assert_eq!(Some(samples), bytes(&expected));
    }
});
