#![doc = "Encode-only H.264 driver for the x264 reference comparison."]

use coreav_h264_encoder::{
    AccessUnit, Colour, Deblocking, Encoder, Gop, Limits, Picture, Plane, RateMode, Settings,
};
use std::{
    env, fs,
    io::{BufWriter, Read, Write},
    time::Instant,
};

/// The RECON of a timed call: nothing reads the reconstruction, so the
/// encoder does not return it.
const UNREAD: &str = "/dev/null";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [
        width,
        height,
        quality,
        frames,
        input,
        stream,
        reconstruction,
        interval,
        threads,
    ] = args.as_slice()
    else {
        return Err(
            "usage: x264_reference WIDTH HEIGHT QP|crf:CRF FRAMES INPUT STREAM RECON INTERVAL THREADS (0 = automatic)"
                .into(),
        );
    };
    let (w, h, n): (usize, usize, usize) = (width.parse()?, height.parse()?, frames.parse()?);
    let size = w * h * 3 / 2;
    let checked = reconstruction != UNREAD;
    let settings = Settings {
        frame_rate: Default::default(),
        sample_aspect_ratio: Default::default(),
        width: w,
        height: h,
        rate_mode: match quality.strip_prefix("crf:") {
            Some(crf) => RateMode::Crf(crf.parse()?),
            None => RateMode::FixedQp(quality.parse()?),
        },
        deblocking: Deblocking::Enabled,
        gop: Gop::Fixed {
            idr_interval: interval.parse()?,
        },
        colour: Colour {
            full_range: false,
            primaries: 1,
            transfer: 1,
            matrix: 1,
            chroma_location: 0,
        },
    };
    let limits = Limits {
        frames: n as u64,
        ..Limits::default()
    };
    let mut encoder = match threads.parse::<usize>()? {
        0 => Encoder::new(settings, limits)?,
        count => Encoder::with_threads(settings, limits, count)?,
    };
    if !checked {
        encoder = encoder.without_reconstruction();
    }
    let mut recon = vec![0; if checked { size * n } else { 0 }];
    let start = Instant::now();
    let mut raw = fs::File::open(input)?;
    let mut bytes = BufWriter::new(fs::File::create(stream)?);
    let mut write = |units: Vec<AccessUnit>| -> Result<(), Box<dyn std::error::Error>> {
        for unit in units {
            for nal in unit.nals {
                bytes.write_all(&[0, 0, 0, 1])?;
                bytes.write_all(&nal)?;
            }
            if checked {
                let at = usize::try_from(unit.presentation)? * size;
                recon
                    .get_mut(at..at + size)
                    .ok_or("presentation index out of range")?
                    .copy_from_slice(&unit.reconstruction);
            }
        }
        Ok(())
    };
    let mut frame = vec![0; size];
    for _ in 0..n {
        raw.read_exact(&mut frame)?;
        let (y, chroma) = frame.split_at(w * h);
        let (cb, cr) = chroma.split_at(w * h / 4);
        write(encoder.encode(Picture {
            y: Plane::new(y, w, w, h)?,
            cb: Plane::new(cb, w / 2, w / 2, h / 2)?,
            cr: Plane::new(cr, w / 2, w / 2, h / 2)?,
        })?)?;
    }
    write(encoder.finish()?)?;
    bytes.flush()?;
    let seconds = start.elapsed().as_secs_f64();
    if checked {
        fs::write(reconstruction, &recon)?;
    }
    println!("{seconds}");
    Ok(())
}
