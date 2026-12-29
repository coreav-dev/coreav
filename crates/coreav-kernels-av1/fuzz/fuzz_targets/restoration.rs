#![no_main]
use coreav_kernels_av1::{
    BitDepth, Pixel, Plane, PlaneMut, RestorationBlock, Source, self_guided_filter, wiener_filter,
};
use coreav_kernels_av1_fuzz::{Input, same};

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let block = RestorationBlock {
        x: input.size(0, 9),
        y: input.size(0, 9),
        w: input.size(0, 70),
        h: input.size(0, 12),
        to_y: input.size(0, 9),
    };
    let width = (block.x + block.w + input.size(0, 9)).max(1);
    let height = (block.y.max(block.to_y) + block.h + input.size(0, 9)).max(1);
    let stride = width + input.size(0, 9);
    // No stream has a block outside its stripe or past the plane's end.
    let outside = if input.byte() & 3 == 0 { 3 } else { 0 };
    let (above, below) = (input.range(-outside, 9), input.range(-outside, 9));
    let past_x = input.size(0, outside as usize).min(width - 1);
    let past_y = input.size(0, outside as usize).min(height - 1);
    // Beyond what a frame header can give, too.
    let any = input.byte() & 7 == 0;
    let reach = if any { 200 } else { 63 };
    let coeffs = [(); 2].map(|()| [(); 3].map(|()| input.range(-reach, reach) as i32));
    let largest = if any { 300 } else { 140 };
    let params = [
        input.range(0, 2) as i32,
        input.range(1, largest) as i32,
        input.range(0, 2) as i32,
        input.range(1, largest) as i32,
    ];
    let reach = if any { 500 } else { 128 };
    let xqd = [(); 2].map(|()| input.range(-reach, reach) as i32);
    let mut curr = input.samples::<P>(stride * height, bit_depth);
    input.word();
    let mut cdef = input.samples::<P>(stride * height, bit_depth);
    if input.byte() & 1 == 1 {
        // Samples close to each other, which the box filters smooth.
        let middle = input.range(0, (1 << bit_depth.bits()) - 1);
        for sample in curr.iter_mut().chain(&mut cdef) {
            *sample = P::clip(middle + input.range(-9, 9), bit_depth);
        }
    }
    let source = Source {
        curr: Plane::new(&curr, stride, width, height).unwrap(),
        cdef: Plane::new(&cdef, stride, width, height).unwrap(),
        plane_end_x: width - 1 - past_x,
        plane_end_y: height - 1 - past_y,
        stripe_start_y: block.y as isize - above as isize,
        stripe_end_y: (block.y + block.h) as isize - 1 + below as isize,
    };
    let restored = |f: &dyn Fn(&mut PlaneMut<'_, P>) -> Option<()>| {
        let mut data = vec![P::default(); stride * height];
        let done = f(&mut PlaneMut::new(&mut data, stride, width, height).unwrap());
        (done, data)
    };
    same(|| restored(&|to| wiener_filter(&source, to, block, coeffs, bit_depth)));
    same(|| restored(&|to| self_guided_filter(&source, to, block, params, xqd, bit_depth)));
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    match input.byte() % 3 {
        0 => run::<u8>(&mut input, BitDepth::Eight),
        1 => run::<u16>(&mut input, BitDepth::Ten),
        _ => run::<u16>(&mut input, BitDepth::Twelve),
    }
});
