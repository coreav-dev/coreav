use coreav_kernels_hevc::{
    BitDepth, Component, InterPrediction, MotionVector, PredictionWeight, Rect, RectMut, RefPlane,
};

pub fn compare(data: &[u8], fractional: Option<bool>) {
    if data.len() < 14 {
        return;
    }
    let depth = BitDepth::new(if data[0] & 1 == 0 { 8 } else { 10 }).unwrap();
    let component = if data[0] & 2 == 0 {
        Component::Luma
    } else {
        Component::Chroma
    };
    let limit = if component == Component::Luma { 64 } else { 32 };
    let phases = if component == Component::Luma { 4 } else { 8 };
    let width = 1 + usize::from(data[1]) % limit;
    let height = 1 + usize::from(data[2]) % limit;
    let source_width = 1 + usize::from(data[3]) % 79;
    let source_height = 1 + usize::from(data[4]) % 79;
    let source_stride = source_width + usize::from(data[5] % 9);
    let output_stride = width + usize::from(data[6] % 9);
    let mut source = vec![u16::MAX; source_stride * (source_height - 1) + source_width];
    for y in 0..source_height {
        for x in 0..source_width {
            let position = 14 + (2 * (y * source_width + x)) % (data.len() - 13);
            let low = data.get(position).copied().unwrap_or(0);
            let high = data.get(position + 1).copied().unwrap_or(0);
            let value = u16::from_le_bytes([low, high]);
            source[y * source_stride + x] = if data[0] & 4 == 0 {
                value & depth.max_sample()
            } else {
                value
            };
        }
    }
    let mx = i16::from_le_bytes([data[7], data[8]]);
    let my = i16::from_le_bytes([data[9], data[10]]);
    let config = InterPrediction {
        depth,
        component,
        x: if data[0] & 8 == 0 {
            usize::from(data[11])
        } else {
            i32::MAX as usize + 1
        },
        y: usize::from(data[12]),
        motion: match fractional {
            Some(true) => MotionVector {
                x: mx,
                y: (my & !(phases - 1)) + 1 + i16::from(data[13]) % (phases - 1),
            },
            Some(false) => MotionVector {
                x: (mx & !(phases - 1)) + 1 + i16::from(data[13]) % (phases - 1),
                y: my & !(phases - 1),
            },
            None => MotionVector { x: mx, y: my },
        },
    };
    let reference = RefPlane::new(&source, source_stride, source_width, source_height).unwrap();
    let mut automatic = vec![i32::MAX; output_stride * (height - 1) + width];
    let mut scalar = automatic.clone();
    let actual = coreav_kernels_hevc::interpolate_inter(
        config,
        reference,
        RectMut::new(&mut automatic, output_stride, width, height).unwrap(),
    );
    let expected = coreav_kernels_hevc::interpolate_inter_scalar(
        config,
        reference,
        RectMut::new(&mut scalar, output_stride, width, height).unwrap(),
    );
    assert_eq!(actual, expected);
    assert_eq!(automatic, scalar);
    if actual.is_err() {
        assert!(automatic.iter().all(|&value| value == i32::MAX));
    }
    if source
        .chunks(source_stride)
        .all(|row| coreav_kernels_hevc::samples_fit(depth, &row[..source_width]))
    {
        let mut checked = vec![i32::MAX; output_stride * (height - 1) + width];
        let result = coreav_kernels_hevc::interpolate_inter(
            config,
            reference.checked_for(depth),
            RectMut::new(&mut checked, output_stride, width, height).unwrap(),
        );
        assert_eq!(result, expected);
        assert_eq!(checked, scalar);
    }
    let mut fused = vec![u16::MAX; output_stride * (height - 1) + width];
    let mut rounded = fused.clone();
    let mut predictor = vec![0; width * height];
    let fused_result = coreav_kernels_hevc::predict_inter_uni(
        config,
        reference,
        RectMut::new(&mut fused, output_stride, width, height).unwrap(),
        &mut predictor,
        &mut [0; 512],
    );
    let mut dense = vec![0; width * height];
    let rounded_result = coreav_kernels_hevc::interpolate_inter_scalar(
        config,
        reference,
        RectMut::new(&mut dense, width, width, height).unwrap(),
    )
    .and_then(|()| {
        coreav_kernels_hevc::predict_uni(
            depth,
            Rect::new(&dense, width, width, height).unwrap(),
            RectMut::new(&mut rounded, output_stride, width, height).unwrap(),
        )
    });
    assert_eq!(fused_result, rounded_result);
    assert_eq!(fused, rounded);

    let other = InterPrediction {
        motion: MotionVector {
            x: my,
            y: config.motion.x,
        },
        ..config
    };
    let mut averaged = vec![u16::MAX; output_stride * (height - 1) + width];
    let mut separate = averaged.clone();
    let mut second = vec![0; width * height];
    let mut rows = [0; 512];
    let averaged_result = coreav_kernels_hevc::predict_inter_first(
        config,
        reference,
        [width, height],
        &mut predictor,
        &mut rows,
    )
    .and_then(|first| {
        coreav_kernels_hevc::predict_inter_second(
            other,
            reference,
            first,
            RectMut::new(&mut averaged, output_stride, width, height).unwrap(),
            &mut second,
            &mut rows,
        )
    });
    let interpolated = [(config, &mut dense), (other, &mut second)]
        .into_iter()
        .try_for_each(|(config, values)| {
            coreav_kernels_hevc::interpolate_inter_scalar(
                config,
                reference,
                RectMut::new(values, width, width, height).unwrap(),
            )
        });
    let separate_result = interpolated.and_then(|()| {
        let one = PredictionWeight::new(0, 1, 0).unwrap();
        coreav_kernels_hevc::combine_reference(
            depth,
            one,
            Rect::new(&dense, width, width, height).unwrap(),
            Some((one, Rect::new(&second, width, width, height).unwrap())),
            RectMut::new(&mut separate, output_stride, width, height).unwrap(),
        )
    });
    assert_eq!(averaged_result, separate_result);
    assert_eq!(averaged, separate);

    let bytes = |samples: &[u16]| samples.iter().map(|&value| value as u8).collect::<Vec<_>>();
    let inside = source
        .chunks(source_stride)
        .all(|row| coreav_kernels_hevc::samples_fit(depth, &row[..source_width]));
    if depth.bits() != 8 || !inside {
        return;
    }
    let source = bytes(&source);
    let reference = RefPlane::new(&source, source_stride, source_width, source_height).unwrap();
    let mut output = vec![u8::MAX; fused.len()];
    let result = coreav_kernels_hevc::predict_inter_uni(
        config,
        reference,
        RectMut::new(&mut output, output_stride, width, height).unwrap(),
        &mut predictor,
        &mut [0; 512],
    );
    assert_eq!(result, fused_result);
    assert_eq!(output, bytes(&fused));
    output.fill(u8::MAX);
    let result = coreav_kernels_hevc::predict_inter_first(
        config,
        reference,
        [width, height],
        &mut predictor,
        &mut rows,
    )
    .and_then(|first| {
        coreav_kernels_hevc::predict_inter_second(
            other,
            reference,
            first,
            RectMut::new(&mut output, output_stride, width, height).unwrap(),
            &mut second,
            &mut rows,
        )
    });
    assert_eq!(result, averaged_result);
    assert_eq!(output, bytes(&averaged));
}
