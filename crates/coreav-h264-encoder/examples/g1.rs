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
    let (args, deblocking) = if args.len() == 14 {
        let enabled = args
            .last()
            .ok_or("missing deblocking choice")?
            .parse::<bool>()?;
        (
            args.get(..13).ok_or("missing picture arguments")?,
            if enabled {
                Deblocking::Enabled
            } else {
                Deblocking::Disabled
            },
        )
    } else {
        (args.as_slice(), Deblocking::Disabled)
    };
    let [
        width,
        height,
        qp,
        frames,
        input,
        output,
        reconstruction,
        decoded,
        range,
        primaries,
        transfer,
        matrix,
        location,
    ] = args
    else {
        return Err("usage: g1 WIDTH HEIGHT QP FRAMES INPUT OUTPUT RECON DECODED FULL_RANGE PRIMARIES TRANSFER MATRIX CHROMA_LOCATION [DEBLOCKING]".into());
    };
    let width = width.parse::<usize>()?;
    let height = height.parse::<usize>()?;
    let frames = frames.parse::<u64>()?;
    let settings = Settings {
        frame_rate: Default::default(),
        sample_aspect_ratio: Default::default(),
        width,
        height,
        rate_mode: coreav_h264_encoder::RateMode::FixedQp(qp.parse()?),
        deblocking,
        gop: Gop::AllIntra,
        colour: Colour {
            full_range: range.parse()?,
            primaries: primaries.parse()?,
            transfer: transfer.parse()?,
            matrix: matrix.parse()?,
            chroma_location: location.parse()?,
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
        return Err("CoreAV frame count mismatch".into());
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
