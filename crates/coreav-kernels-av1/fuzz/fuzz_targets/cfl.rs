#![no_main]
use coreav_kernels_av1::{BitDepth, Cfl, Pixel, Plane, PlaneMut, predict_cfl};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let (log2w, log2h) = (input.size(2, 5) as u32, input.size(2, 5) as u32);
    let (sub_x, sub_y) = input.pick(&[(false, false), (true, false), (true, true)]);
    let (x, y) = (input.size(0, 9), input.size(0, 9));
    let (width, height) = (x + (1 << log2w), y + (1 << log2h));
    let luma_width = (width << u8::from(sub_x)) + 3;
    let luma_height = (height << u8::from(sub_y)) + 3;
    let cfl = Cfl {
        x,
        y,
        log2w,
        log2h,
        sub_x,
        sub_y,
        max_luma_w: input.size(0, luma_width),
        max_luma_h: input.size(0, luma_height),
        alpha: input.range(-17, 17) as i32,
    };
    let stride = width + input.size(0, 3);
    let before = input.samples::<P>(stride * height, bit_depth);
    input.byte();
    let luma = input.samples::<P>(luma_width * luma_height, bit_depth);
    same(|| {
        let mut data = before.clone();
        let luma = Plane::new(&luma, luma_width, luma_width, luma_height).unwrap();
        let mut chroma = PlaneMut::new(&mut data, stride, width, height).unwrap();
        let done = predict_cfl(&mut chroma, &luma, &cfl, bit_depth);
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
