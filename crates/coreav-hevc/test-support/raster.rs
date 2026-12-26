use super::{Result, pcm, writer::Writer};

fn profile(writer: &mut Writer, depth: u32, rows: u32) {
    writer.u(2, 0);
    writer.flag(false);
    writer.u(5, if depth == 10 { 2 } else { 1 });
    writer.u(32, 0);
    writer.u(4, 0);
    writer.u(32, 0);
    writer.u(12, 0);
    let level = match rows {
        ..=256 => 120,
        257..=832 => 150,
        _ => 186,
    };
    writer.u(8, level);
}

pub(super) fn stream(predicted: bool) -> Result<Vec<Vec<u8>>> {
    stream_geometry(predicted, 32, 4)
}

#[derive(Clone, Copy)]
pub(super) struct Tiles {
    pub(super) rows: u32,
    pub(super) across: bool,
    pub(super) dependent: bool,
}

pub(super) fn stream_geometry(predicted: bool, rows: u32, dpb: u32) -> Result<Vec<Vec<u8>>> {
    stream_tiles(predicted, rows, dpb, None)
}

fn tiled_pps(tiles: Tiles) -> Vec<u8> {
    let mut pps = Writer::default();
    pps.ue(0);
    pps.ue(0);
    pps.flag(tiles.dependent);
    pps.flag(false);
    pps.u(3, 0);
    pps.flag(false);
    pps.flag(false);
    pps.ue(0);
    pps.ue(0);
    pps.se(0);
    for _ in 0..3 {
        pps.flag(false);
    }
    pps.se(0);
    pps.se(0);
    for _ in 0..4 {
        pps.flag(false);
    }
    pps.flag(true);
    pps.flag(false);
    pps.ue(0);
    pps.ue(tiles.rows - 1);
    pps.flag(true);
    pps.flag(tiles.across);
    pps.flag(true);
    pps.flag(true);
    pps.flag(false);
    pps.flag(false);
    pps.se(0);
    pps.se(0);
    pps.flag(false);
    pps.flag(false);
    pps.ue(0);
    pps.flag(false);
    pps.flag(false);
    pcm::escaped(34, &pps.rbsp())
}

pub(super) fn stream_tiles(
    predicted: bool,
    rows: u32,
    dpb: u32,
    tiles: Option<Tiles>,
) -> Result<Vec<Vec<u8>>> {
    stream_depth(8, predicted, rows, dpb, tiles)
}

pub(super) fn stream_depth(
    depth: u32,
    predicted: bool,
    rows: u32,
    dpb: u32,
    tiles: Option<Tiles>,
) -> Result<Vec<Vec<u8>>> {
    stream_cropped(depth, predicted, rows, dpb, tiles, 0)
}

/// Hides `2 * crop` luma rows at the bottom.
pub(super) fn stream_cropped(
    depth: u32,
    predicted: bool,
    rows: u32,
    dpb: u32,
    tiles: Option<Tiles>,
    crop: u32,
) -> Result<Vec<Vec<u8>>> {
    assert!((1..=1024).contains(&rows));
    assert!(tiles.is_none_or(|tiles| (2..=rows.min(44)).contains(&tiles.rows)));
    assert!(tiles.is_none_or(|tiles| !(predicted && tiles.dependent)));
    assert!((1..=16).contains(&dpb));
    let fixture = pcm::pcm_fixture(8, 8, false)?;
    let mut vps = Writer::default();
    vps.u(4, 0);
    vps.flag(true);
    vps.flag(true);
    vps.u(6, 0);
    vps.u(3, 0);
    vps.flag(true);
    vps.u(16, 0xffff);
    profile(&mut vps, depth, rows);
    vps.flag(false);
    for value in [dpb - 1, dpb - 1, 0] {
        vps.ue(value);
    }
    vps.u(6, 0);
    vps.ue(0);
    vps.flag(false);
    vps.flag(false);
    let mut sps = Writer::default();
    sps.u(4, 0);
    sps.u(3, 0);
    sps.flag(true);
    profile(&mut sps, depth, rows);
    for value in [0, 1, 16, rows * 16] {
        sps.ue(value);
    }
    sps.flag(crop != 0);
    if crop != 0 {
        for value in [0, 0, 0, crop] {
            sps.ue(value);
        }
    }
    sps.ue(depth - 8);
    sps.ue(depth - 8);
    sps.ue(0);
    sps.flag(false);
    for value in [dpb - 1, dpb - 1, 0, 1, 0, 0, 1, 0, 0] {
        sps.ue(value);
    }
    for flag in [false, false, false, true] {
        sps.flag(flag);
    }
    sps.u(4, 7);
    sps.u(4, 7);
    sps.ue(1);
    sps.ue(0);
    sps.flag(tiles.is_none());
    sps.ue(0);
    for _ in 0..5 {
        sps.flag(false);
    }
    let mut nals = vec![
        pcm::escaped(32, &vps.rbsp()),
        pcm::escaped(33, &sps.rbsp()),
        tiles.map_or_else(|| fixture.sets[2].clone(), tiled_pps),
    ];
    for picture in 0..2 {
        let inter = predicted && picture != 0;
        for row in 0..rows {
            let mut header = Writer::default();
            header.flag(row == 0);
            if !inter {
                header.flag(false);
            }
            header.ue(0);
            let step = if tiles.is_some() { 9 } else { 1 };
            let value = ((37 + picture * 5 + row * step) % 200) as u8;
            let dependent = tiles.is_some_and(|tiles| {
                tiles.dependent && (0..tiles.rows).all(|tile| row != tile * rows / tiles.rows)
            });
            if row != 0 {
                if tiles.is_some_and(|tiles| tiles.dependent) {
                    header.flag(dependent);
                }
                header.u(rows.next_power_of_two().trailing_zeros(), row);
            }
            if dependent {
                header.ue(0);
                let mut rbsp = header.rbsp();
                rbsp.extend([0x8c, 0x80]);
                rbsp.extend(core::iter::repeat_n(value, 16 * 16 * 3 / 2));
                rbsp.extend([0xfe, 0x80]);
                nals.push(pcm::escaped(19, &rbsp));
                continue;
            }
            header.ue(if inter { 1 } else { 2 });
            if inter {
                header.u(4, 1);
                header.flag(false);
                header.ue(1);
                header.ue(0);
                header.ue(0);
                header.flag(true);
                header.flag(false);
                header.ue(4);
            }
            header.se(0);
            if tiles.is_some() {
                header.flag(true);
                header.ue(0);
            }
            let mut rbsp = header.rbsp();
            if inter {
                rbsp.extend([0xfe, 0xe0]);
            } else {
                rbsp.extend([0x86, 0x80]);
                rbsp.extend(core::iter::repeat_n(value, 16 * 16 * 3 / 2));
                rbsp.extend([0xfe, 0x80]);
            }
            nals.push(pcm::escaped(if inter { 1 } else { 19 }, &rbsp));
        }
    }
    Ok(nals)
}
