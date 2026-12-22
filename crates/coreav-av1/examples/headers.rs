//! Reads an AV1 stream (IVF, or a low-overhead OBU stream) and prints
//! every OBU, every syntax element read, every frame header's sizes and
//! every frame shown, one per line, for `scripts/av1_headers.py`.
//!
//! ```text
//! cargo run --release -p coreav-av1 --example headers -- STREAM
//! ```
//!
//! Lines: `unit N` starts the Nth temporal unit (IVF frame, or the data up
//! to the next temporal delimiter); `obu TYPE BYTES`; `element POSITION NAME WIDTH RAW VALUE`;
//! `frame WIDTH HEIGHT UPSCALED RENDER_WIDTH RENDER_HEIGHT SUBSAMPLING_X SUBSAMPLING_Y BIT_DEPTH TILE_COLS TILE_ROWS`;
//! `shown WIDTH HEIGHT BIT_DEPTH SUBSAMPLING_X SUBSAMPLING_Y MONO EXISTING TEMPORAL_ID SPATIAL_ID MATRIX`;
//! `tiles FIRST LAST DATA` after each tile group, where `DATA` is `decoded`
//! or `inter-frame` ([`TileData`]);
//! `samples STATE [MD5]` after the tile group that completes a frame, where
//! `STATE` is `final`, `unfiltered`, `unpredicted` or `not-decoded`
//! ([`FrameSamples`]) and `MD5` the MD5 of a final frame's planes, each
//! row's samples in order (two bytes each, least significant first, above
//! 8 bits), as FFmpeg's `framemd5` hashes them;
//! and, if the stream is refused, `error REASON` with exit status 1.

use std::io::Write;
use std::process::ExitCode;

use coreav_av1::{FrameSamples, Limits, Obu, Parser, Picture, Row, TileData};
use md5::{Digest, Md5};

fn ivf_frames(data: &[u8]) -> Option<Vec<&[u8]>> {
    if data.get(..4)? != b"DKIF" {
        return None;
    }
    let header_len = usize::from(u16::from_le_bytes([*data.get(6)?, *data.get(7)?]));
    let mut at = header_len;
    let mut frames = Vec::new();
    while at < data.len() {
        let size = <[u8; 4]>::try_from(data.get(at..at + 4)?).ok()?;
        let size = u32::from_le_bytes(size) as usize;
        frames.push(data.get(at + 12..at + 12 + size)?);
        at += 12 + size;
    }
    Some(frames)
}

fn run(data: &[u8], out: &mut impl Write) -> std::io::Result<Result<(), coreav_av1::Error>> {
    let limits = Limits {
        max_width: 1 << 16,
        max_height: 1 << 16,
        max_pixels: 1 << 32,
    };
    let mut parser = Parser::new(limits);
    parser.set_trace(true);
    let units = ivf_frames(data).unwrap_or_else(|| vec![data]);
    let mut unit = 0;
    let ivf = data.starts_with(b"DKIF");
    if ivf {
        writeln!(out, "unit 0")?;
    }
    for (n, mut rest) in units.into_iter().enumerate() {
        if ivf && n > 0 {
            unit += 1;
            writeln!(out, "unit {unit}")?;
        }
        while !rest.is_empty() {
            let (obu, used) = match parser.read_obu(rest) {
                Ok(read) => read,
                Err(e) => return Ok(Err(e)),
            };
            if !ivf && obu == Obu::TemporalDelimiter {
                writeln!(out, "unit {unit}")?;
                unit += 1;
            }
            let bytes = rest.get(..used).unwrap_or_default();
            writeln!(out, "obu {} {}", obu_name(&obu), bytes.len())?;
            for element in parser.trace() {
                writeln!(out, "element {element}")?;
            }
            let header = matches!(obu, Obu::FrameHeader { .. })
                || matches!(obu, Obu::TileGroup { .. })
                    && bytes.first().is_some_and(|b| (b >> 3) & 15 == 6);
            if let (true, Some(h), Some(s)) =
                (header, parser.frame_header(), parser.sequence_header())
            {
                if !h.show_existing_frame {
                    let z = &h.size;
                    writeln!(
                        out,
                        "frame {} {} {} {} {} {} {} {} {} {}",
                        z.frame_width,
                        z.frame_height,
                        z.upscaled_width,
                        z.render_width,
                        z.render_height,
                        u8::from(s.color.subsampling_x),
                        u8::from(s.color.subsampling_y),
                        s.color.bit_depth,
                        h.tile_info.tile_cols,
                        h.tile_info.tile_rows,
                    )?;
                }
            }
            if let Obu::TileGroup {
                tg_start,
                tg_end,
                tile_data,
                ..
            } = obu
            {
                let data = match tile_data {
                    TileData::Decoded => "decoded",
                    TileData::InterFrame => "inter-frame",
                };
                writeln!(out, "tiles {tg_start} {tg_end} {data}")?;
            }
            if let Obu::TileGroup {
                samples: Some(samples),
                ..
            } = obu
            {
                match (samples, parser.picture()) {
                    (FrameSamples::Final, Some(picture)) => {
                        writeln!(out, "samples final {}", md5_hex(picture))?;
                    }
                    (FrameSamples::Unfiltered, _) => writeln!(out, "samples unfiltered")?,
                    (FrameSamples::Unpredicted, _) => writeln!(out, "samples unpredicted")?,
                    _ => writeln!(out, "samples not-decoded")?,
                }
            }
            let shown = match obu {
                Obu::FrameHeader { shown } | Obu::TileGroup { shown, .. } => shown,
                _ => None,
            };
            if let Some(f) = shown {
                writeln!(
                    out,
                    "shown {} {} {} {} {} {} {} {} {} {}",
                    f.width,
                    f.height,
                    f.bit_depth,
                    u8::from(f.subsampling_x),
                    u8::from(f.subsampling_y),
                    u8::from(f.mono_chrome),
                    u8::from(f.existing),
                    f.temporal_id,
                    f.spatial_id,
                    parser
                        .sequence_header()
                        .map_or(2, |s| s.color.matrix_coefficients),
                )?;
            }
            rest = rest.get(used..).unwrap_or_default();
        }
    }
    Ok(Ok(()))
}

fn md5_hex(picture: &Picture) -> String {
    let mut md5 = Md5::new();
    for plane in 0..picture.planes() {
        let (_, height) = picture.size(plane).unwrap_or_default();
        for y in 0..height {
            match picture.row(plane, y) {
                Some(Row::Eight(row)) => md5.update(row),
                Some(Row::High(row)) => {
                    for sample in row {
                        md5.update(sample.to_le_bytes());
                    }
                }
                None => {}
            }
        }
    }
    md5.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn obu_name(obu: &Obu) -> &'static str {
    match obu {
        Obu::SequenceHeader => "sequence_header",
        Obu::TemporalDelimiter => "temporal_delimiter",
        Obu::FrameHeader { .. } => "frame_header",
        Obu::RedundantFrameHeader => "redundant_frame_header",
        Obu::TileGroup { .. } => "tile_group",
        Obu::Metadata(_) => "metadata",
        Obu::TileList { .. } => "tile_list",
        Obu::Padding => "padding",
        Obu::Reserved => "reserved",
        Obu::Dropped => "dropped",
    }
}

fn main() -> ExitCode {
    let Some(path) = std::env::args_os().nth(1) else {
        eprintln!("usage: headers STREAM");
        return ExitCode::from(2);
    };
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(e) => {
            eprintln!("{}: {e}", path.to_string_lossy());
            return ExitCode::from(2);
        }
    };
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let result = run(&data, &mut out);
    let code = match result {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(e)) => {
            let _ = writeln!(out, "error {e}");
            ExitCode::from(1)
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    };
    let _ = out.flush();
    code
}
