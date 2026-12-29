#![no_main]
use coreav_kernels_av1::{
    BitDepth, CdefStrength, Pixel, Plane, PlaneMut, cdef_direction, cdef_filter,
};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let (w, h) = input.pick(&[(8, 8), (4, 4), (4, 8), (8, 4), (5, 3)]);
    let (x, y) = (input.size(0, 5), input.size(0, 5));
    let (width, height) = (x + w + input.size(0, 12), y + h + input.size(0, 5));
    let stride = width + input.size(0, 9);
    // Beyond what a frame header can give, too.
    let any = input.byte() & 7 == 0;
    let shift = if any { 5 } else { bit_depth.bits() - 8 };
    let strength = CdefStrength {
        pri: input.range(0, 15) << shift,
        sec: input.range(0, 4) << shift,
        damping: input.range(0, if any { 20 } else { 10 }),
        dir: input.size(0, 7),
    };
    let to_y = input.size(0, 5);
    let data = input.samples::<P>(stride * height, bit_depth);
    same(|| {
        let mut to = vec![P::default(); stride * (to_y + h)];
        let src = Plane::new(&data, stride, width, height).unwrap();
        let mut dst = PlaneMut::new(&mut to, stride, width, to_y + h).unwrap();
        cdef_filter(src, &mut dst, x, y, to_y, w, h, strength, bit_depth).unwrap();
        to
    });
    same(|| {
        let src = Plane::new(&data, stride, width, height).unwrap();
        cdef_direction(src, x, y, bit_depth)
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
