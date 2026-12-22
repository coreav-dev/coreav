//! The reader on hand-built OBUs: a 64x48 still picture's sequence and
//! frame headers, and what it must refuse.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use coreav_av1::{Error, LimitKind, Limits, Obu, Parser};

/// The fields, most significant bit first, then the trailing bits.
fn payload(fields: &[(u32, u32)]) -> Vec<u8> {
    let mut bits: Vec<bool> = fields
        .iter()
        .flat_map(|&(value, width)| (0..width).rev().map(move |i| value >> i & 1 == 1))
        .collect();
    bits.push(true);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    bits.chunks(8)
        .map(|byte| byte.iter().fold(0u8, |v, &b| v << 1 | u8::from(b)))
        .collect()
}

/// An OBU of `obu_type` with a size field.
fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![obu_type << 3 | 0b010, u8::try_from(payload.len()).unwrap()];
    out.extend_from_slice(payload);
    out
}

/// A reduced still picture header for 64x48 8-bit 4:2:0 (5.5).
fn sequence_header() -> Vec<u8> {
    obu(
        1,
        &payload(&[
            (0, 3),  // seq_profile
            (1, 1),  // still_picture
            (1, 1),  // reduced_still_picture_header
            (0, 5),  // seq_level_idx[0]
            (5, 4),  // frame_width_bits_minus_1
            (5, 4),  // frame_height_bits_minus_1
            (63, 6), // max_frame_width_minus_1
            (47, 6), // max_frame_height_minus_1
            (0, 1),  // use_128x128_superblock
            (0, 1),  // enable_filter_intra
            (0, 1),  // enable_intra_edge_filter
            (0, 1),  // enable_superres
            (0, 1),  // enable_cdef
            (0, 1),  // enable_restoration
            (0, 1),  // high_bitdepth
            (0, 1),  // mono_chrome
            (0, 1),  // color_description_present_flag
            (0, 1),  // color_range
            (0, 2),  // chroma_sample_position
            (0, 1),  // separate_uv_delta_q
            (0, 1),  // film_grain_params_present
        ]),
    )
}

/// The key frame's uncompressed header under that sequence header (5.9).
fn frame_header_fields() -> Vec<(u32, u32)> {
    vec![
        (0, 1),  // disable_cdf_update
        (0, 1),  // allow_screen_content_tools
        (0, 1),  // render_and_frame_size_different
        (1, 1),  // uniform_tile_spacing_flag
        (32, 8), // base_q_idx
        (0, 1),  // DeltaQYDc delta_coded
        (0, 1),  // DeltaQUDc delta_coded
        (0, 1),  // DeltaQUAc delta_coded
        (0, 1),  // using_qmatrix
        (0, 1),  // segmentation_enabled
        (0, 1),  // delta_q_present
        (0, 6),  // loop_filter_level[0]
        (0, 6),  // loop_filter_level[1]
        (0, 3),  // loop_filter_sharpness
        (0, 1),  // loop_filter_delta_enabled
        (0, 1),  // tx_mode_select
        (0, 1),  // reduced_tx_set
    ]
}

fn frame_header() -> Vec<u8> {
    obu(3, &payload(&frame_header_fields()))
}

fn read_all(parser: &mut Parser, mut data: &[u8]) -> Result<Vec<Obu>, Error> {
    let mut obus = Vec::new();
    while !data.is_empty() {
        let (obu, used) = parser.read_obu(data)?;
        assert!(used > 0 && used <= data.len());
        obus.push(obu);
        data = &data[used..];
    }
    Ok(obus)
}

#[test]
fn a_still_picture_header_gives_its_size() {
    let mut parser = Parser::new(Limits::default());
    let stream = [sequence_header(), frame_header()].concat();
    let obus = read_all(&mut parser, &stream).unwrap();
    assert_eq!(
        obus,
        [Obu::SequenceHeader, Obu::FrameHeader { shown: None }]
    );
    let header = parser.frame_header().unwrap();
    assert_eq!(
        (header.size.upscaled_width, header.size.frame_height),
        (64, 48)
    );
    assert_eq!(
        (header.size.render_width, header.size.render_height),
        (64, 48)
    );
}

#[test]
fn a_frame_over_the_limits_is_refused() {
    let stream = [sequence_header(), frame_header()].concat();
    for (limits, kind) in [
        (
            Limits {
                max_width: 63,
                ..Limits::default()
            },
            LimitKind::Width,
        ),
        (
            Limits {
                max_height: 47,
                ..Limits::default()
            },
            LimitKind::Height,
        ),
        (
            Limits {
                max_pixels: 64 * 48 - 1,
                ..Limits::default()
            },
            LimitKind::Pixels,
        ),
    ] {
        let mut parser = Parser::new(limits);
        assert_eq!(read_all(&mut parser, &stream), Err(Error::Limit(kind)));
    }
}

#[test]
fn a_frame_header_needs_a_sequence_header() {
    let mut parser = Parser::new(Limits::default());
    assert!(read_all(&mut parser, &frame_header()).is_err());
}

#[test]
fn a_frame_header_must_end_in_its_trailing_bits() {
    let mut fields = frame_header_fields();
    fields.push((1, 3));
    let mut parser = Parser::new(Limits::default());
    let stream = [sequence_header(), obu(3, &payload(&fields))].concat();
    assert!(read_all(&mut parser, &stream).is_err());
}

#[test]
fn a_size_past_the_data_is_truncated() {
    let mut header = sequence_header();
    header.pop();
    let mut parser = Parser::new(Limits::default());
    assert!(matches!(
        read_all(&mut parser, &header),
        Err(Error::Truncated(_))
    ));
}

#[test]
fn every_prefix_and_every_flipped_bit_is_read_or_refused() {
    let stream = [sequence_header(), frame_header()].concat();
    for end in 0..stream.len() {
        let _ = read_all(&mut Parser::new(Limits::default()), &stream[..end]);
    }
    for bit in 0..stream.len() * 8 {
        let mut flipped = stream.clone();
        flipped[bit / 8] ^= 0x80 >> (bit % 8);
        let _ = read_all(&mut Parser::new(Limits::default()), &flipped);
    }
}
