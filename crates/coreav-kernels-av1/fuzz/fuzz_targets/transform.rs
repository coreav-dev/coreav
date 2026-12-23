#![no_main]
use coreav_kernels_av1::{
    BitDepth, Pixel, PlaneMut, TxSize, TxType, conformance_broken, inverse_transform_add,
    without_simd,
};
use coreav_kernels_av1_fuzz::Input;

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let size = TxSize::from_value(input.size(0, 18)).unwrap();
    let tx_type = TxType::from_value(input.size(0, 15)).unwrap();
    let (log2w, log2h) = size.log2();
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let (tw, th) = (w.min(32), h.min(32));
    let (x, y) = (input.size(0, 17), input.size(0, 2));
    let stride = x + w + input.size(0, 17);
    let largest = 1i64 << (7 + bit_depth.bits());
    let mut dequant = vec![0; tw * th];
    for _ in 0..input.size(0, 64) {
        let (row, column) = (input.size(0, th - 1), input.size(0, tw - 1));
        let v = input.range(-largest.min(32768), largest.min(32768) - 1);
        dequant[row * tw + column] = (v * (largest / largest.min(32768))) as i32;
    }
    let before = input.samples::<P>(stride * (y + h), bit_depth);
    let transform = || {
        let mut data = before.clone();
        let mut plane = PlaneMut::new(&mut data, stride, stride, y + h).unwrap();
        let done =
            inverse_transform_add(&mut plane, x, y, size, tx_type, false, &dequant, bit_depth);
        (done, data)
    };
    conformance_broken();
    let expected = without_simd(transform);
    // The specification defines no output for coefficients that leave the
    // ranges of section 7.13.2.
    if !conformance_broken() {
        assert!(transform() == expected, "the kernels differ");
    }
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    match input.byte() % 3 {
        0 => run::<u8>(&mut input, BitDepth::Eight),
        1 => run::<u16>(&mut input, BitDepth::Ten),
        _ => run::<u16>(&mut input, BitDepth::Twelve),
    }
});
