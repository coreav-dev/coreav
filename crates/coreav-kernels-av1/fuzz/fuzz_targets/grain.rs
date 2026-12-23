#![no_main]
use coreav_kernels_av1::{BitDepth, FilmGrain, GrainFrame, Pixel, PlaneMut, film_grain};
use coreav_kernels_av1_fuzz::{Input, same};

/// Up to `most` scaling points, in increasing order unless they pass 255.
fn points<const N: usize>(input: &mut Input<'_>, most: usize) -> (u8, [u8; N], [u8; N]) {
    let count = input.size(0, most);
    let (mut values, mut scalings) = ([0; N], [0; N]);
    let mut next = input.byte() >> 3;
    for (value, scaling) in values.iter_mut().zip(&mut scalings).take(count) {
        (*value, *scaling) = (next, input.byte());
        next = next.wrapping_add(1 + input.byte() % 24);
    }
    (count as u8, values, scalings)
}

fn run<P: Pixel>(input: &mut Input<'_>, bit_depth: BitDepth) {
    let (num_y_points, point_y_value, point_y_scaling) = points(input, 14);
    let (num_cb_points, point_cb_value, point_cb_scaling) = points(input, 10);
    let (num_cr_points, point_cr_value, point_cr_scaling) = points(input, 10);
    let flags = input.byte();
    let flag = |bit: u32| flags >> bit & 1 == 1;
    let grain = FilmGrain {
        apply_grain: true,
        grain_seed: input.word(),
        num_y_points,
        point_y_value,
        point_y_scaling,
        chroma_scaling_from_luma: flag(0),
        num_cb_points,
        point_cb_value,
        point_cb_scaling,
        num_cr_points,
        point_cr_value,
        point_cr_scaling,
        grain_scaling_minus_8: input.byte() % 4,
        ar_coeff_lag: input.byte() % 4,
        ar_coeffs_y_plus_128: [(); 24].map(|()| input.byte()),
        ar_coeffs_cb_plus_128: [(); 25].map(|()| input.byte()),
        ar_coeffs_cr_plus_128: [(); 25].map(|()| input.byte()),
        ar_coeff_shift_minus_6: input.byte() % 4,
        grain_scale_shift: input.byte() % 4,
        cb_mult: input.byte(),
        cb_luma_mult: input.byte(),
        cb_offset: input.word() % 512,
        cr_mult: input.byte(),
        cr_luma_mult: input.byte(),
        cr_offset: input.word() % 512,
        overlap_flag: flag(1),
        clip_to_restricted_range: flag(2),
        ..FilmGrain::NONE
    };
    let (sub_x, sub_y) = input.pick(&[(false, false), (true, false), (true, true)]);
    let frame = GrainFrame {
        w: input.size(1, 90),
        h: input.size(1, 70),
        sub_x,
        sub_y,
        mono_chrome: flag(3) && flag(4),
        mc_identity: flag(5),
    };
    let sides = [(false, false), (sub_x, sub_y), (sub_x, sub_y)].map(|(x, y)| {
        let halved = |side: usize, sub: bool| (side + usize::from(sub)) >> u8::from(sub);
        (halved(frame.w, x), halved(frame.h, y))
    });
    let before = sides.map(|(w, h)| input.samples::<P>((w + 2) * h, bit_depth));
    same(|| {
        let mut data = before.clone();
        let mut sides = sides.iter();
        let mut planes = data.each_mut().map(|data| {
            let &(w, h) = sides.next().unwrap();
            PlaneMut::new(data, w + 2, w, h).unwrap()
        });
        let done = film_grain(&grain, &mut planes, frame, bit_depth);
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
