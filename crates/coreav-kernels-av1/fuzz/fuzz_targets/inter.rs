#![no_main]
use coreav_kernels_av1::{
    BitDepth, Blend, InterBlock, InterpFilter, Mask, Pixel, Plane, PlaneMut,
    block_inter_prediction, difference_weight_mask, overlap_blend, write_compound,
    write_inter_intra, write_prediction,
};
use coreav_kernels_av1_fuzz::{Input, same};

const FILTERS: [InterpFilter; 4] = [
    InterpFilter::EightTap,
    InterpFilter::EightTapSmooth,
    InterpFilter::EightTapSharp,
    InterpFilter::Bilinear,
];

fn predict<P: Pixel>(
    input: &mut Input<'_>,
    bit_depth: BitDepth,
    compound: bool,
    (w, h): (usize, usize),
) -> Vec<i32> {
    let (width, height) = (input.size(1, 160), input.size(1, 160));
    let stride = width + input.size(0, 31);
    // The picture can end before the plane that holds it.
    let last_x = width - 1 - input.size(0, 9).min(width - 1);
    let last_y = height - 1 - input.size(0, 9).min(height - 1);
    let position = |input: &mut Input<'_>, side: usize, last: usize| {
        input.range(-(side as i64) - 12, last as i64 + 12) * 1024 + input.range(0, 1023)
    };
    let block = InterBlock {
        x: position(input, w, last_x),
        y: position(input, h, last_y),
        x_step: 1024,
        y_step: 1024,
        w,
        h,
        last_x,
        last_y,
        filter: [input.pick(&FILTERS), input.pick(&FILTERS)],
        compound,
    };
    let data = input.samples::<P>(stride * (height - 1) + width, bit_depth);
    let data = [data, vec![P::default(); stride - width]].concat();
    same(|| {
        let reference = Plane::new(&data, stride, width, height).unwrap();
        let mut pred = vec![0; w * h];
        block_inter_prediction(&reference, &block, bit_depth, &mut pred).unwrap();
        pred
    })
}

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let size = |input: &mut Input<'_>| input.pick(&[2, 4, 8, 16, 32, 64, 128, 3, 12, 24, 40]);
    let (w, h) = (size(input), size(input));
    let single = predict::<P>(input, bit_depth, false, (w, h));
    let preds = [(); 2].map(|()| predict::<P>(input, bit_depth, true, (w, h)));
    let preds = [&preds[0][..], &preds[1][..]];
    let (x, y) = (input.size(0, 9), input.size(0, 2));
    let (vw, vh) = (input.size(0, w), input.size(0, h));
    let (sub_x, sub_y) = input.pick(&[(false, false), (true, false), (true, true)]);
    let from_left = input.byte() & 1 == 0;
    let mask_type = input.byte() & 1 == 0;
    let (fwd, bck) = input.pick(&[(9, 7), (11, 5), (12, 4), (13, 3), (7, 9), (5, 11), (3, 13)]);
    let stride = w << u8::from(sub_x);
    let mut weights = input.samples::<u8>(stride * (h << u8::from(sub_y)), BitDepth::Eight);
    for weight in &mut weights {
        *weight %= 65;
    }
    let (width, height) = (x + vw + 3, y + vh);
    let before = input.samples::<P>(width * height, bit_depth);
    let compare = |f: &dyn Fn(&mut PlaneMut<'_, P>) -> Option<()>| {
        same(|| {
            let mut data = before.clone();
            f(&mut PlaneMut::new(&mut data, width, width, height).unwrap()).unwrap();
            data
        });
    };
    let mask = Mask {
        weights: &weights,
        stride,
        sub_x,
        sub_y,
    };
    compare(&|p| write_prediction(p, x, y, vw, vh, &single, w, bit_depth));
    compare(&|p| write_inter_intra(p, x, y, vw, vh, &single, w, &mask, bit_depth));
    for blend in [
        Blend::Average,
        Blend::Distance { fwd, bck },
        Blend::Mask(&mask),
    ] {
        compare(&|p| write_compound(p, x, y, vw, vh, preds, w, blend, bit_depth));
    }
    compare(&|p| {
        overlap_blend(
            p,
            (x, y),
            (vw, vh),
            &single,
            w,
            &weights,
            from_left,
            bit_depth,
        )
    });
    same(|| {
        let mut mask = vec![0; w * h];
        difference_weight_mask(preds, vw, vh, w, mask_type, bit_depth, &mut mask).unwrap();
        mask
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
