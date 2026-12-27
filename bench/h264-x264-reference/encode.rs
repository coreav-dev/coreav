#![doc = "Encode-only H.264 driver for the x264 reference comparison."]

use coreav_h264_encoder::{
    Colour, Deblocking, Encoder, Gop, Limits, Picture, Plane, RateMode, Settings,
};
use std::{env, fs, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [
        width,
        height,
        qp,
        frames,
        input,
        stream,
        reconstruction,
        interval,
        threads,
    ] = args.as_slice()
    else {
        return Err(
            "usage: x264_reference WIDTH HEIGHT QP FRAMES INPUT STREAM RECON INTERVAL THREADS (0 = automatic)"
                .into(),
        );
    };
    let (w, h, n): (usize, usize, usize) = (width.parse()?, height.parse()?, frames.parse()?);
    let raw = fs::read(input)?;
    let size = w * h * 3 / 2;
    if raw.len() < size * n {
        return Err("input holds fewer pictures than requested".into());
    }
    let settings = Settings {
        frame_rate: Default::default(),
        sample_aspect_ratio: Default::default(),
        width: w,
        height: h,
        rate_mode: RateMode::FixedQp(qp.parse()?),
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
    let mut bytes = Vec::new();
    let mut recon = vec![0; size * n];
    let mut write = |units: Vec<coreav_h264_encoder::AccessUnit>| -> Result<(), Box<dyn std::error::Error>> {
        for unit in units {
            for nal in unit.nals {
                bytes.extend_from_slice(&[0, 0, 0, 1]);
                bytes.extend_from_slice(&nal);
            }
            if env::var_os("EXP_FIX").is_some() {
                continue;
            }
            let at = usize::try_from(unit.presentation)? * size;
            recon
                .get_mut(at..at + size)
                .ok_or("presentation index out of range")?
                .copy_from_slice(&unit.reconstruction);
        }
        Ok(())
    };
    let start = Instant::now();
    for frame in raw.chunks_exact(size).take(n) {
        let (y, chroma) = frame.split_at(w * h);
        let (cb, cr) = chroma.split_at(w * h / 4);
        write(encoder.encode(Picture {
            y: Plane::new(y, w, w, h)?,
            cb: Plane::new(cb, w / 2, w / 2, h / 2)?,
            cr: Plane::new(cr, w / 2, w / 2, h / 2)?,
        })?)?;
    }
    write(encoder.finish()?)?;
    let seconds = start.elapsed().as_secs_f64();
    fs::write(stream, &bytes)?;
    fs::write(reconstruction, &recon)?;
    println!("{seconds}");
    Ok(())
}
