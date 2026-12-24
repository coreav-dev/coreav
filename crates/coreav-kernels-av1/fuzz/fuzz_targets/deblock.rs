#![no_main]
use coreav_kernels_av1::{BitDepth, FilterSize, Pass, Pixel, PlaneMut, Strength, loop_filter_edge};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let size = input.pick(&[FilterSize::Four, FilterSize::Eight, FilterSize::Sixteen]);
    let pass = input.pick(&[Pass::Vertical, Pass::Horizontal]);
    let chroma = input.byte() & 1 == 1;
    let lines = input.size(0, 40);
    let (across, along) = (input.size(0, 9), input.size(0, 3));
    let (wide, long) = (across + input.size(1, 9), along + input.size(1, 44));
    let (x, y, width, height) = match pass {
        Pass::Vertical => (across, along, wide, long),
        Pass::Horizontal => (along, across, long, wide),
    };
    let stride = width + input.size(0, 3);
    let strength = Strength {
        limit: input.byte(),
        blimit: input.byte(),
        thresh: input.byte(),
    };
    let mut before = input.samples::<P>(stride * height, bit_depth);
    if input.byte() & 1 == 1 {
        // Samples close to each other, on which the wide filters run.
        let middle = input.range(0, (1 << bit_depth.bits()) - 1);
        for sample in &mut before {
            *sample = P::clip(middle + input.range(-2, 2), bit_depth);
        }
    }
    same(|| {
        let mut data = before.clone();
        let mut plane = PlaneMut::new(&mut data, stride, width, height).unwrap();
        let done = loop_filter_edge(
            &mut plane, x, y, pass, lines, size, chroma, strength, bit_depth,
        );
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
