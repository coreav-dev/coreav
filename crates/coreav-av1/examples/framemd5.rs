//! Decodes an AV1 stream and prints the MD5 of each frame it outputs and of
//! all of them, for `scripts/av1_conformance.py`.
//!
//! ```text
//! cargo run --release -p coreav-av1 --example framemd5 -- [--annexb]
//!     [--operating-point N] [--all-layers] [--no-film-grain] [--decode-only]
//!     [--threads N] STREAM
//! ```
//!
//! The stream is IVF, a length-delimited bitstream (Annex B) with
//! `--annexb`, or else a low-overhead OBU stream whose temporal units start
//! at its temporal delimiters. `--operating-point` selects the operating
//! point (`choose_operating_point( )`, default 0). Of each temporal unit the
//! decoder outputs its last shown frame, which is the highest spatial layer
//! of the operating point (7.18.1), or with `--all-layers` every shown
//! frame. `--no-film-grain` outputs frames without their film grain;
//! `--decode-only` decodes and prints only the `output` lines, of nothing,
//! for timing. `--threads` decodes up to N frames at once (default 1); the
//! lines are the same whatever the number.
//!
//! Lines: `operating-points N` for each sequence header that starts a coded
//! video sequence with `operating_points_cnt_minus_1 + 1` other than the
//! last one printed;
//! `format-change N` when a sequence header in temporal unit `N` (from 0)
//! changes `color_config( )`;
//! `frame WIDTH HEIGHT BIT_DEPTH SUBSAMPLING_X SUBSAMPLING_Y MONO MATRIX TYPE EXISTING TEMPORAL_ID SPATIAL_ID MD5`
//! for each output frame, with `MATRIX` its `matrix_coefficients`, `TYPE`
//! its `frame_type` and `EXISTING` 1 when `show_existing_frame` shows it, where `MD5` hashes its planes' rows in order (two
//! bytes a sample, least significant first, above 8 bits), as FFmpeg's
//! `framemd5` does; then `output MD5`, the MD5 of all output frames one
//! after another, each written as 4:2:0 when monochrome, with both chroma
//! planes holding `1 << (BitDepth - 1)`; then `output-luma MD5`, the same
//! with monochrome frames written as their one plane; and, if the stream is refused,
//! `error REASON` before it with exit status 1.

use std::collections::VecDeque;
use std::io::Write;
use std::process::ExitCode;

use coreav_av1::{ColorConfig, LengthDelimited, Limits, Obu, Parser, Picture, Result, Row, Shown};
use md5::{Digest, Md5};

struct Options {
    annexb: bool,
    operating_point: usize,
    all_layers: bool,
    film_grain: bool,
    decode_only: bool,
    threads: usize,
}

/// What a line is printed for: `operating-points` and `format-change` as
/// they are, and a frame that may still be decoding.
enum Event {
    Line(String),
    Frame(Shown, u8, Picture),
}

struct Output<'w, W: Write> {
    out: &'w mut W,
    all: Md5,
    luma: Md5,
    pending: Option<Event>,
    /// The lines to print, in order.
    events: VecDeque<Event>,
    operating_points: Option<u8>,
    color: Option<ColorConfig>,
    unit: usize,
}

/// A frame's `frame` line, its bytes as `output` hashes them, and how
/// many of them are its planes' samples.
type Frame = (String, Vec<u8>, usize);

impl<W: Write> Output<'_, W> {
    fn shown(&mut self, shown: Shown, matrix: u8, picture: &Picture, all_layers: bool) {
        let frame = Event::Frame(shown, matrix, picture.clone());
        if all_layers {
            self.events.push_back(frame);
        } else {
            self.pending = Some(frame);
        }
    }

    /// Prints the lines of all but the last `kept` events, and of those the
    /// ones whose frames are decoded before them.
    fn print(&mut self, kept: usize) -> std::io::Result<Result<()>> {
        while let Some(event) = self.events.front() {
            if let Event::Frame(_, _, picture) = event {
                if self.events.len() <= kept && !picture.is_ready() {
                    break;
                }
                if let Err(e) = picture.wait() {
                    return Ok(Err(e));
                }
            }
            match self.events.pop_front() {
                Some(Event::Line(line)) => writeln!(self.out, "{line}")?,
                Some(Event::Frame(shown, matrix, picture)) => {
                    self.write(frame(shown, matrix, &picture))?;
                }
                None => {}
            }
        }
        Ok(Ok(()))
    }

    fn obu(&mut self, obu: Obu, parser: &Parser, all_layers: bool) -> std::io::Result<Result<()>> {
        let Some(sequence) = parser.sequence_header() else {
            return Ok(Ok(()));
        };
        if obu == Obu::SequenceHeader {
            let count = sequence.operating_points_cnt_minus_1 + 1;
            if self.operating_points != Some(count) {
                self.operating_points = Some(count);
                self.events
                    .push_back(Event::Line(format!("operating-points {count}")));
            }
            if self.color.is_some_and(|c| c != sequence.color) {
                self.events
                    .push_back(Event::Line(format!("format-change {}", self.unit)));
            }
            self.color = Some(sequence.color);
        }
        if let (Some(shown), Some(picture)) = (shown(obu), parser.picture()) {
            self.shown(
                shown,
                sequence.color.matrix_coefficients,
                picture,
                all_layers,
            );
        }
        self.print(parser.frames_in_flight() - 1)
    }

    fn end_unit(&mut self) {
        self.events.extend(self.pending.take());
    }

    fn write(&mut self, (line, bytes, samples): Frame) -> std::io::Result<()> {
        self.all.update(&bytes);
        self.luma.update(bytes.get(..samples).unwrap_or_default());
        writeln!(self.out, "{line}")
    }
}

/// A frame's `frame` line and its bytes as `output` hashes them.
fn frame(shown: Shown, matrix: u8, picture: &Picture) -> Frame {
    let mut bytes = Vec::new();
    for plane in 0..picture.planes() {
        let (_, height) = picture.size(plane).unwrap_or_default();
        for y in 0..height {
            match picture.row(plane, y) {
                Some(Row::Eight(row)) => bytes.extend_from_slice(row),
                Some(Row::High(row)) => row.iter().for_each(|s| bytes.extend(s.to_le_bytes())),
                None => {}
            }
        }
    }
    let md5: String = Md5::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let (width, height) = picture.size(0).unwrap_or_default();
    let mono = picture.planes() == 1;
    let line = format!(
        "frame {width} {height} {} {} {} {} {matrix} {:?} {} {} {} {md5}",
        picture.bit_depth(),
        u8::from(shown.subsampling_x),
        u8::from(shown.subsampling_y),
        u8::from(mono),
        shown.frame_type,
        u8::from(shown.existing),
        shown.temporal_id,
        shown.spatial_id,
    );
    let samples = bytes.len();
    if mono {
        let samples = 2 * width.div_ceil(2) * height.div_ceil(2);
        let middle = 1u16 << (picture.bit_depth() - 1);
        for _ in 0..samples {
            if picture.bit_depth() == 8 {
                bytes.push(middle as u8);
            } else {
                bytes.extend(middle.to_le_bytes());
            }
        }
    }
    (line, bytes, samples)
}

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

fn shown(obu: Obu) -> Option<Shown> {
    match obu {
        Obu::FrameHeader { shown } | Obu::TileGroup { shown, .. } => shown,
        _ => None,
    }
}

fn decode<W: Write>(
    data: &[u8],
    options: &Options,
    output: &mut Output<'_, W>,
) -> std::io::Result<Result<()>> {
    let limits = Limits {
        max_width: 1 << 16,
        max_height: 1 << 16,
        max_pixels: 1 << 32,
        max_frame_bytes: u64::MAX,
        max_memory_bytes: u64::MAX,
    };
    let mut parser = Parser::new(limits).with_threads(options.threads);
    parser.set_operating_point(options.operating_point);
    parser.set_film_grain(options.film_grain);
    let read = read(data, options, output, &mut parser)?;
    Ok(parser.finish().and(read))
}

/// Reads the stream up to its end or the first error met, which may come
/// before one of a frame still decoding.
fn read<W: Write>(
    data: &[u8],
    options: &Options,
    output: &mut Output<'_, W>,
    parser: &mut Parser,
) -> std::io::Result<Result<()>> {
    if options.annexb {
        for (n, unit) in LengthDelimited::temporal_units(data).enumerate() {
            output.unit = n;
            let unit = match unit {
                Ok(unit) => unit,
                Err(e) => return Ok(Err(e)),
            };
            for obu in LengthDelimited::temporal_unit_obus(unit) {
                let obu = match obu.and_then(|obu| parser.read_whole_obu(obu)) {
                    Ok(obu) => obu,
                    Err(e) => return Ok(Err(e)),
                };
                if !options.decode_only
                    && let Err(e) = output.obu(obu, parser, options.all_layers)?
                {
                    return Ok(Err(e));
                }
            }
            output.end_unit();
        }
        return Ok(Ok(()));
    }
    let units = ivf_frames(data).unwrap_or_else(|| vec![data]);
    let ivf = data.starts_with(b"DKIF");
    let mut delimiters = 0;
    for (n, mut rest) in units.into_iter().enumerate() {
        if ivf {
            output.unit = n;
        }
        while !rest.is_empty() {
            let (obu, used) = match parser.read_obu(rest) {
                Ok(read) => read,
                Err(e) => return Ok(Err(e)),
            };
            if !ivf && obu == Obu::TemporalDelimiter {
                output.end_unit();
                output.unit = delimiters;
                delimiters += 1;
            }
            if !options.decode_only
                && let Err(e) = output.obu(obu, parser, options.all_layers)?
            {
                return Ok(Err(e));
            }
            rest = rest.get(used..).unwrap_or_default();
        }
        output.end_unit();
    }
    Ok(Ok(()))
}

fn main() -> ExitCode {
    let mut options = Options {
        annexb: false,
        operating_point: 0,
        all_layers: false,
        film_grain: true,
        decode_only: false,
        threads: 1,
    };
    let mut path = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--annexb") => options.annexb = true,
            Some("--all-layers") => options.all_layers = true,
            Some("--no-film-grain") => options.film_grain = false,
            Some("--decode-only") => options.decode_only = true,
            Some("--operating-point") => match args.next().and_then(|n| n.to_str()?.parse().ok()) {
                Some(op) => options.operating_point = op,
                None => path = None,
            },
            Some("--threads") => match args.next().and_then(|n| n.to_str()?.parse().ok()) {
                Some(threads) => options.threads = threads,
                None => path = None,
            },
            _ => path = Some(arg),
        }
    }
    let Some(path) = path else {
        eprintln!(
            "usage: framemd5 [--annexb] [--operating-point N] [--all-layers] [--no-film-grain] \
             [--decode-only] [--threads N] STREAM"
        );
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
    let mut output = Output {
        out: &mut out,
        all: Md5::new(),
        luma: Md5::new(),
        pending: None,
        events: VecDeque::new(),
        operating_points: None,
        color: None,
        unit: 0,
    };
    let decoded = decode(&data, &options, &mut output);
    let printed = output.print(0);
    let result = decoded.and_then(|decoded| Ok(printed?.and(decoded)));
    let code = match result {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(e)) => {
            let _ = writeln!(output.out, "error {e}");
            ExitCode::from(1)
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let all: String = output
        .all
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let luma: String = output
        .luma
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let _ = writeln!(out, "output {all}");
    let _ = writeln!(out, "output-luma {luma}");
    let _ = out.flush();
    code
}
