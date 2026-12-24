#![no_main]
use coreav_kernels_av1::{BitDepth, Pixel, PlaneMut, TxSize, TxType, inverse_transform_add};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let size = TxSize::from_value(input.size(0, 18)).unwrap();
    let tx_type = TxType::from_value(input.size(0, 15)).unwrap();
    let (log2w, log2h) = size.log2();
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let (tw, th) = (w.min(32), h.min(32));
    let (x, y) = (input.size(0, 17), input.size(0, 2));
    let stride = x + w + input.size(0, 17);
    // Any coefficients, beyond the range the kernel clamps them to too: the
    // kernels agree on streams that do not conform as well.
    let shift = input.size(0, usize::from(bit_depth.bits() > 8) * 4 + 1);
    let mut dequant = vec![0; tw * th];
    if input.byte() & 3 == 0 {
        for c in &mut dequant {
            *c = i32::from(input.word() as i16) << shift;
        }
    } else {
        for _ in 0..input.size(0, 64) {
            let (row, column) = (input.size(0, th - 1), input.size(0, tw - 1));
            dequant[row * tw + column] = i32::from(input.word() as i16) << shift;
        }
    }
    let before = input.samples::<P>(stride * (y + h), bit_depth);
    same(|| {
        let mut data = before.clone();
        let mut plane = PlaneMut::new(&mut data, stride, stride, y + h).unwrap();
        let done =
            inverse_transform_add(&mut plane, x, y, size, tx_type, false, &dequant, bit_depth);
        (done, data)
    });
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    match input.byte() % 3 {
        0 => run::<u8>(&mut input, BitDepth::Eight),
        1 => run::<u16>(&mut input, BitDepth::Ten),
        _ => run::<u16>(&mut input, BitDepth::Twelve),
    }
});
