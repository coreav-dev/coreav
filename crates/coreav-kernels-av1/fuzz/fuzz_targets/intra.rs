#![no_main]
use coreav_kernels_av1::{BitDepth, Intra, IntraMode, Pixel, PlaneMut, predict_intra};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let (log2w, log2h) = (input.size(2, 6) as u32, input.size(2, 6) as u32);
    let flags = input.byte();
    let flag = |bit: u32| flags >> bit & 1 == 1;
    let (have_left, have_above) = (flag(0), flag(1));
    let (x, y) = (
        usize::from(have_left) + input.size(0, 5),
        usize::from(have_above) + input.size(0, 5),
    );
    let width = x + (1 << log2w) + input.size(0, 70);
    let height = y + (1 << log2h) + input.size(0, 70);
    let stride = width + input.size(0, 3);
    let mode = match input.byte() % 10 {
        0 => IntraMode::Dc,
        1 => IntraMode::Smooth,
        2 => IntraMode::SmoothV,
        3 => IntraMode::SmoothH,
        4 => IntraMode::Paeth,
        5 => IntraMode::Filter(input.byte() % 6),
        _ => IntraMode::Directional(input.range(34, 214) as i32),
    };
    let intra = Intra {
        x,
        y,
        log2w,
        log2h,
        have_left,
        have_above,
        have_above_right: flag(2),
        have_below_left: flag(3),
        max_x: input.size(x, width - 1),
        max_y: input.size(y, height - 1),
        mode,
        edge_filter: flag(4).then_some(flag(5)),
    };
    let before = input.samples::<P>(stride * height, bit_depth);
    same(|| {
        let mut data = before.clone();
        let mut plane = PlaneMut::new(&mut data, stride, width, height).unwrap();
        let done = predict_intra(&mut plane, &intra, bit_depth);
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
