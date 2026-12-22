use super::*;

const DEPTH: BitDepth = BitDepth::Eight;

fn upscale(src: &[u8], size: Upscale) -> Option<Vec<u8>> {
    let mut out = vec![0u8; 64 * 4];
    let mut dst = PlaneMut::new(&mut out, 64, 64, 4).unwrap();
    superres_upscale(Plane::new(src, 64, 64, 4).unwrap(), &mut dst, size, DEPTH)?;
    Some(out)
}

#[test]
fn a_constant_row_stays_constant() {
    let src = vec![77u8; 64 * 4];
    let size = Upscale {
        downscaled_w: 22,
        upscaled_w: 33,
        h: 4,
        src_w: 24,
    };
    let out = upscale(&src, size).unwrap();
    for y in 0..4 {
        assert!(out[y * 64..y * 64 + 33].iter().all(|&v| v == 77), "row {y}");
        assert!(
            out[y * 64 + 33..y * 64 + 64].iter().all(|&v| v == 0),
            "row {y}"
        );
    }
}

#[test]
fn a_ramp_stays_a_ramp_across_the_upscaled_width() {
    let src: Vec<u8> = (0..64 * 4).map(|i| (4 * (i % 64)) as u8).collect();
    let size = Upscale {
        downscaled_w: 32,
        upscaled_w: 48,
        h: 4,
        src_w: 32,
    };
    let out = upscale(&src, size).unwrap();
    let row = &out[..48];
    assert!(row.windows(2).all(|w| w[0] <= w[1]), "{row:?}");
    assert!(row[0] <= 4 && row[47] >= 120, "{row:?}");
}

#[test]
fn columns_past_the_decoded_area_are_never_read() {
    let mut src = vec![50u8; 64 * 4];
    let size = Upscale {
        downscaled_w: 20,
        upscaled_w: 30,
        h: 4,
        src_w: 24,
    };
    let before = upscale(&src, size).unwrap();
    for y in 0..4 {
        src[y * 64 + 24..y * 64 + 64].fill(255);
    }
    assert_eq!(upscale(&src, size).unwrap(), before);
}

#[test]
fn sizes_outside_the_planes_or_not_upscaling_are_refused() {
    let src = vec![0u8; 64 * 4];
    for size in [
        Upscale {
            downscaled_w: 30,
            upscaled_w: 30,
            h: 4,
            src_w: 32,
        },
        Upscale {
            downscaled_w: 30,
            upscaled_w: 65,
            h: 4,
            src_w: 32,
        },
        Upscale {
            downscaled_w: 30,
            upscaled_w: 40,
            h: 5,
            src_w: 32,
        },
        Upscale {
            downscaled_w: 30,
            upscaled_w: 40,
            h: 4,
            src_w: 0,
        },
    ] {
        assert_eq!(upscale(&src, size), None, "{size:?}");
    }
}
