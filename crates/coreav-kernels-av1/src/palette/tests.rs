use super::*;

#[test]
fn each_sample_takes_the_color_its_index_names() {
    let mut samples = vec![0u8; 8 * 8];
    let mut plane = PlaneMut::new(&mut samples, 8, 8, 8).unwrap();
    let palette = [10, 20, 250];
    let map: Vec<u8> = (0..4 * 6).map(|i| (i % 3) as u8).collect();
    predict_palette(&mut plane, 4, 2, 4, 4, &palette, &map, 6, BitDepth::Eight).unwrap();
    for i in 0..8 {
        for j in 0..8 {
            let expected = if (2..6).contains(&i) && j >= 4 {
                palette[((i - 2) * 6 + j - 4) % 3]
            } else {
                0
            };
            assert_eq!(u16::from(samples[i * 8 + j]), expected, "{i} {j}");
        }
    }
}

#[test]
fn an_index_past_the_palette_or_a_block_outside_the_plane_writes_nothing() {
    let mut samples = vec![0u16; 8 * 8];
    let mut plane = PlaneMut::new(&mut samples, 8, 8, 8).unwrap();
    let mut map = [1u8; 16];
    map[15] = 2;
    let palette = [700, 900];
    assert!(predict_palette(&mut plane, 0, 0, 4, 4, &palette, &map, 4, BitDepth::Ten).is_none());
    assert!(
        predict_palette(&mut plane, 6, 0, 4, 2, &palette, &[0; 16], 4, BitDepth::Ten).is_none()
    );
    assert!(
        predict_palette(&mut plane, 0, 0, 4, 4, &palette, &[0; 15], 4, BitDepth::Ten).is_none()
    );
    assert!(samples.iter().all(|&s| s == 0));
}

#[test]
fn a_stride_whose_rows_overflow_writes_nothing() {
    let mut samples = vec![0u8; 4 * 4];
    let mut plane = PlaneMut::new(&mut samples, 4, 4, 4).unwrap();
    let refused = predict_palette(
        &mut plane,
        0,
        0,
        1,
        2,
        &[9],
        &[0],
        usize::MAX,
        BitDepth::Eight,
    );
    assert!(refused.is_none());
    assert!(samples.iter().all(|&s| s == 0));
}
