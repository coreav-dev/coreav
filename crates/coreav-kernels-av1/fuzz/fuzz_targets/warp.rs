#![no_main]
use coreav_kernels_av1::{BitDepth, Pixel, Plane, WarpBlock, block_warp};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let (width, height) = (input.size(1, 90), input.size(1, 90));
    let stride = width + input.size(0, 31);
    let sides = [8, 16, 32, 64, 128, 9, 12, 23];
    let (w, h) = (input.pick(&sides), input.pick(&sides));
    // Changes the shears allow most of the time, or any.
    let most = input.pick(&[40, 2000, 1 << 13, 1 << 15]);
    let mut near = |v: i64| v + input.range(-most, most);
    let changes = [near(1 << 16), near(0), near(0), near(1 << 16)];
    let far =
        |input: &mut Input<'_>| input.range(-(1 << 15), 1 << 15) << 7 | i64::from(input.byte());
    let [a, b, c, d] = changes;
    let flags = input.byte();
    let flag = |bit: u32| flags >> bit & 1 == 1;
    let block = WarpBlock {
        params: [far(input), far(input), a, b, c, d],
        x: input.size(0, 90),
        y: input.size(0, 90),
        w,
        h,
        sub_x: flag(0),
        sub_y: flag(1),
        last_x: width - 1 - input.size(0, 9).min(width - 1),
        last_y: height - 1 - input.size(0, 9).min(height - 1),
        compound: flag(2),
    };
    let data = input.samples::<P>(stride * height, bit_depth);
    same(|| {
        let reference = Plane::new(&data, stride, width, height).unwrap();
        let mut pred = vec![0; w * h];
        let done = block_warp(&reference, &block, bit_depth, &mut pred);
        (done, pred)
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
