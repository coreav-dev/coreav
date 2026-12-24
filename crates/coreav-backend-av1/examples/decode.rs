//! Decodes every frame of an AV1 stream in IVF and prints how many it shows,
//! for `scripts/av1_corpus_speed.py`.
//!
//! ```text
//! cargo run --release -p coreav-backend-av1 --example decode -- [--threads N] STREAM.ivf
//! ```
//!
//! `--threads` decodes up to N frames at once (default 1).

use std::process::ExitCode;

use coreav_av1::{Limits, Obu, Parser};

fn decode(data: &[u8], threads: usize) -> Result<usize, String> {
    let short = "the IVF file is cut short";
    if data.get(..4) != Some(b"DKIF") {
        return Err("not an IVF file".into());
    }
    let header = data.get(6..).and_then(|d| d.first_chunk()).ok_or(short)?;
    let mut rest = data
        .get(usize::from(u16::from_le_bytes(*header))..)
        .ok_or(short)?;
    let mut parser = Parser::new(Limits {
        max_width: 1 << 16,
        max_height: 1 << 16,
        max_pixels: 1 << 32,
        max_frame_bytes: u64::MAX,
        max_memory_bytes: u64::MAX,
    })
    .with_threads(threads);
    let mut shown = 0;
    while !rest.is_empty() {
        let size = rest.first_chunk::<4>().ok_or(short)?;
        let end = 12 + u32::from_le_bytes(*size) as usize;
        let mut unit = rest.get(12..end).ok_or(short)?;
        while !unit.is_empty() {
            let (obu, used) = parser.read_obu(unit).map_err(|e| e.to_string())?;
            if let Obu::FrameHeader { shown: Some(_), .. } | Obu::TileGroup { shown: Some(_), .. } =
                obu
            {
                shown += usize::from(parser.picture().is_some());
            }
            unit = unit.get(used..).unwrap_or_default();
        }
        rest = rest.get(end..).unwrap_or_default();
    }
    parser.finish().map_err(|e| e.to_string())?;
    Ok(shown)
}

fn main() -> ExitCode {
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut threads = Some(1);
    if args.first().is_some_and(|a| a == "--threads") && args.len() == 3 {
        threads = args.get(1).and_then(|n| n.to_str()?.parse().ok());
        args.drain(..2);
    }
    let (Some(threads), [path]) = (threads, args.as_slice()) else {
        eprintln!("usage: decode [--threads N] STREAM.ivf");
        return ExitCode::from(2);
    };
    let result = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|data| decode(&data, threads));
    match result {
        Ok(shown) => {
            println!("{shown}");
            if std::env::var_os("AV1_COUNTS").is_some() {
                eprintln!("{:?}", coreav_av1::counts::WAITS);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
