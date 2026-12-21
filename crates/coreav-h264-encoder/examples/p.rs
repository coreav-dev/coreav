//! Test-only raw-picture driver and independent CoreAV reconstruction check.
#![forbid(unsafe_code)]

use coreav_h264_encoder::{Colour, Deblocking, Encoder, Gop, Limits, Picture, Plane, Settings};
use std::{
    env,
    fs::File,
    io::{Read, Write},
};

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [
        width,
        height,
        qp,
        frames,
        input,
        output,
        reconstruction,
        decoded,
        deblocking,
        interval,
        metadata @ ..,
    ] = args.as_slice()
    else {
        return Err(
            "usage: p WIDTH HEIGHT QP_OR_crf:N FRAMES INPUT OUTPUT RECON DECODED DEBLOCKING INTERVAL [FPS_NUM FPS_DEN SAR_NUM SAR_DEN]".into(),
        );
    };
    let deblocking = if deblocking.parse::<bool>()? {
        Deblocking::Enabled
    } else {
        Deblocking::Disabled
    };
    let width = width.parse::<usize>()?;
    let height = height.parse::<usize>()?;
    let frames = frames.parse::<u64>()?;
    let (frame_rate, sample_aspect_ratio) = match metadata {
        [] => (Default::default(), Default::default()),
        [num, den, sar_num, sar_den] => (
            coreav_h264_encoder::FrameRate::new(num.parse()?, den.parse()?)?,
            if sar_num == "0" && sar_den == "1" {
                Default::default()
            } else {
                coreav_h264_encoder::SampleAspectRatio::new(sar_num.parse()?, sar_den.parse()?)?
            },
        ),
        _ => return Err("expected four optional timing and aspect terms".into()),
    };
    let settings = Settings {
        frame_rate,
        sample_aspect_ratio,
        width,
        height,
        rate_mode: match qp.strip_prefix("crf:") {
            Some(value) => coreav_h264_encoder::RateMode::Crf(value.parse()?),
            None => coreav_h264_encoder::RateMode::FixedQp(qp.parse()?),
        },
        deblocking,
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
    let mut encoder = Encoder::new(
        settings,
        Limits {
            frames,
            ..Limits::default()
        },
    )?;
    let decoder =
        coreav_h264::Decoder::with_kernels(coreav_h264::Scalar, coreav_h264::Limits::default())
            .with_mode(coreav_h264::Mode::EveryPicture);
    let mut input = File::open(input)?;
    let output = File::create(output)?;
    let mut sink = Sink {
        width,
        height,
        decoder,
        output,
        recon: File::create(reconstruction)?,
        decoded: File::create(decoded)?,
        ready: std::collections::BTreeMap::new(),
        written: 0,
        pending: std::collections::BTreeMap::new(),
        checked: 0,
    };
    let ysize = width * height;
    let mut raw = vec![0; ysize * 3 / 2];
    for _ in 0..frames {
        input.read_exact(&mut raw)?;
        let (y, uv) = raw.split_at(ysize);
        let (cb, cr) = uv.split_at(ysize / 4);
        sink.units(encoder.encode(Picture {
            y: Plane::new(y, width, width, height)?,
            cb: Plane::new(cb, width / 2, width / 2, height / 2)?,
            cr: Plane::new(cr, width / 2, width / 2, height / 2)?,
        })?)?;
    }
    let mut extra = [0];
    if input.read(&mut extra)? != 0 {
        return Err("extra input bytes".into());
    }
    sink.units(encoder.finish()?)?;
    sink.decoder.flush()?;
    let pictures = sink.decoder.take_pictures();
    sink.check(pictures)?;
    let decoder = sink.decoder;
    if sink.checked != frames || sink.written != frames || !sink.pending.is_empty() {
        return Err("CoreAV frame count mismatch".into());
    }
    if !decoder.warnings().is_empty() || decoder.warnings_dropped() != 0 {
        return Err("CoreAV decoder reported warnings".into());
    }
    Ok(())
}
struct Sink {
    width: usize,
    height: usize,
    decoder: coreav_h264::Decoder<coreav_h264::Scalar>,
    output: File,
    recon: File,
    decoded: File,
    ready: std::collections::BTreeMap<u64, Vec<u8>>,
    written: u64,
    pending: std::collections::BTreeMap<u64, Vec<u8>>,
    checked: u64,
}

impl Sink {
    fn units(
        &mut self,
        units: Vec<coreav_h264_encoder::AccessUnit>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for au in units {
            for nal in &au.nals {
                self.output.write_all(&[0, 0, 0, 1])?;
                self.output.write_all(nal)?;
                self.decoder.decode_nal(nal)?;
            }
            self.decoder.end_access_unit()?;
            self.ready
                .insert(au.presentation, au.reconstruction.clone());
            while let Some(picture) = self.ready.remove(&self.written) {
                self.recon.write_all(&picture)?;
                self.written += 1;
            }
            self.pending.insert(au.presentation, au.reconstruction);
            let pictures = self.decoder.take_pictures();
            self.check(pictures)?;
        }
        Ok(())
    }

    fn check(
        &mut self,
        pictures: Vec<std::sync::Arc<coreav_h264::Picture>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for picture in pictures {
            let expected = self
                .pending
                .remove(&self.checked)
                .ok_or("decoder emitted an unexpected picture")?;
            let (cb, cr) = picture.chroma();
            let actual: Vec<u8> = picture
                .luma()
                .rows()
                .chain(cb.rows())
                .chain(cr.rows())
                .flatten()
                .copied()
                .collect();
            if picture.width() != self.width
                || picture.height() != self.height
                || actual != expected
            {
                return Err("CoreAV reconstruction mismatch".into());
            }
            self.decoded.write_all(&actual)?;
            self.checked += 1;
        }
        Ok(())
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}
