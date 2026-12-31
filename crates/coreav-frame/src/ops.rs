//! Frame operations on CPU pictures: crop, resize, conversion to
//! RGB and the thumbnail path that resizes and converts in one pass.

use crate::color::{Levels, Lookup, Matrix, RgbLayout, SPAN, row_to_rgb8};
use crate::picture::zeros;
use crate::resample::{
    Channel, Edge, Order, Source, Taps, resample, resample_whole, resample_with_parallelism, taps,
};
use crate::{
    Chroma, ChromaLocation, ColorInfo, Filter, FrameError, Orientation, Picture, PixelFormat, Plane,
};

/// A rectangle of a picture, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl Picture {
    /// Keeps `rect`. Its left and top edges must fall on chroma samples
    /// (even for 4:2:0), so that the chroma planes crop with the luma.
    pub fn crop(&self, rect: Rect) -> Result<Picture, FrameError> {
        let right = rect.x.checked_add(rect.width);
        let bottom = rect.y.checked_add(rect.height);
        if rect.width == 0
            || rect.height == 0
            || right.is_none_or(|r| r > self.width())
            || bottom.is_none_or(|b| b > self.height())
        {
            return Err(FrameError::InvalidGeometry("crop outside the picture"));
        }
        let format = self.format();
        let (sx, sy) = subsampling(format);
        if rect.x % (1 << sx) != 0 || rect.y % (1 << sy) != 0 {
            return Err(FrameError::Unsupported("crop edge between chroma samples"));
        }
        let mut out = Picture::zeroed(rect.width, rect.height, format)?;
        for plane in 0..format.plane_count() {
            let (px, py) = if plane == 0 { (0, 0) } else { (sx, sy) };
            let element = format.element_bytes(plane);
            let x0 = usize::try_from(rect.x >> px)
                .ok()
                .and_then(|x| x.checked_mul(element))
                .ok_or(FrameError::InvalidGeometry("crop offset overflows"))?;
            let y0 = usize::try_from(rect.y >> py)
                .map_err(|_| FrameError::InvalidGeometry("crop offset overflows"))?;
            let (rows, row_bytes) = out
                .plane_rows(plane)
                .ok_or(FrameError::InvalidGeometry("no such plane"))?;
            for y in 0..rows {
                let src = self
                    .row(plane, y0 + y)
                    .and_then(|r| r.get(x0..x0 + row_bytes))
                    .ok_or(FrameError::InvalidGeometry("crop outside the plane"))?;
                if let Some(dst) = out.row_mut(plane, y) {
                    dst.copy_from_slice(src);
                }
            }
        }
        Ok(out)
    }

    /// The same picture in a planar format: [`PixelFormat::SemiPlanar`]
    /// becomes [`PixelFormat::Yuv`] 4:2:0 with the values in the low bits;
    /// other formats are returned as they are.
    pub fn to_planar(&self) -> Result<Picture, FrameError> {
        let PixelFormat::SemiPlanar { depth } = self.format() else {
            return Ok(self.clone());
        };
        let format = PixelFormat::Yuv {
            chroma: crate::Chroma::Cs420,
            depth,
        };
        let bytes = format.sample_bytes();
        let shift = if bytes == 2 { 16 - u32::from(depth) } else { 0 };
        let mut out = Picture::zeroed(self.width(), self.height(), format)?;
        let (rows, _) = out
            .plane_rows(0)
            .ok_or(FrameError::InvalidGeometry("no luma plane"))?;
        for y in 0..rows {
            let src = self
                .row(0, y)
                .ok_or(FrameError::InvalidGeometry("short luma plane"))?;
            if let Some(dst) = out.row_mut(0, y) {
                copy_samples(src, dst, bytes, shift);
            }
        }
        let (crows, _) = out
            .plane_rows(1)
            .ok_or(FrameError::InvalidGeometry("no chroma plane"))?;
        for y in 0..crows {
            let src = self
                .row(1, y)
                .ok_or(FrameError::InvalidGeometry("short chroma plane"))?;
            for (component, plane) in [(0usize, 1usize), (1, 2)] {
                if let Some(dst) = out.row_mut(plane, y) {
                    for (d, pair) in dst.chunks_exact_mut(bytes).zip(src.chunks_exact(2 * bytes)) {
                        let s = pair
                            .get(component * bytes..(component + 1) * bytes)
                            .unwrap_or(&[]);
                        copy_samples(s, d, bytes, shift);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Resizes every plane to its share of `width` × `height`, keeping the
    /// format. Chroma planes keep their siting (`chroma_location`, left
    /// when unknown): [`Picture::resize_with`] with
    /// [`ChromaSiting::Location`].
    pub fn resize(
        &self,
        width: u32,
        height: u32,
        filter: Filter,
        chroma_location: Option<ChromaLocation>,
    ) -> Result<Picture, FrameError> {
        self.resize_with(
            width,
            height,
            filter,
            ChromaSiting::Location(chroma_location),
        )
    }

    /// Resizes every plane to its share of `width` × `height`, keeping the
    /// format, with chroma placed as `siting` says.
    /// [`ChromaSiting::FfmpegCompatible`] gives what FFmpeg's default
    /// `scale` filter gives for the same format
    /// (`docs/design/thumbnails.md`, "Y'CbCr to Y'CbCr").
    pub fn resize_with(
        &self,
        width: u32,
        height: u32,
        filter: Filter,
        siting: ChromaSiting,
    ) -> Result<Picture, FrameError> {
        if let PixelFormat::SemiPlanar { .. } = self.format() {
            return self
                .to_planar()?
                .resize_with(width, height, filter, siting)?
                .to_semi_planar();
        }
        let chroma_location = match siting {
            ChromaSiting::Location(location) => location,
            ChromaSiting::FfmpegCompatible => {
                return self.resize_compatible(width, height, self.format(), filter);
            }
        };
        let format = self.format();
        let mut out = Picture::zeroed(width, height, format)?;
        let siting = chroma_location.unwrap_or(ChromaLocation::Left).offsets();
        let (sx, sy) = subsampling(format);
        let lw = f64::from(self.width()) / f64::from(width);
        let lh = f64::from(self.height()) / f64::from(height);
        for plane in 0..format.plane_count() {
            let (fx, fy) = if plane == 0 { (0, 0) } else { (sx, sy) };
            let (src_w, src_h) = plane_dims(format, plane, self.width(), self.height())?;
            let (dst_w, dst_h) = plane_dims(format, plane, width, height)?;
            let h = axis_taps(src_w, dst_w, lw, fx, siting.0, true, filter)?;
            let v = axis_taps(src_h, dst_h, lh, fy, siting.1, true, filter)?;
            let element = format.element_bytes(plane);
            let sample = format.sample_bytes();
            let channels = element / sample;
            for c in 0..channels {
                let source = self.source(plane, src_w, c * sample, element)?;
                let values = resample(&source, &h, &v, Order::VerticalFirst)?;
                write_channel(&mut out, plane, dst_w, c * sample, element, &values)?;
            }
        }
        Ok(out)
    }

    /// This planar Y'CbCr picture with `chroma`, resampled as FFmpeg's
    /// default scaler does ([`ChromaSiting::FfmpegCompatible`]).
    pub fn with_chroma(&self, chroma: Chroma) -> Result<Picture, FrameError> {
        let depth = self.format().depth();
        let format = PixelFormat::Yuv { chroma, depth };
        self.resize_compatible(self.width(), self.height(), format, Filter::Bicubic)
    }

    /// [`ChromaSiting::FfmpegCompatible`]: every plane from its own size to
    /// its own share of the new size, sample centres aligned on the
    /// plane's own grid, FFmpeg's edges.
    fn resize_compatible(
        &self,
        width: u32,
        height: u32,
        format: PixelFormat,
        filter: Filter,
    ) -> Result<Picture, FrameError> {
        if !matches!(self.format(), PixelFormat::Yuv { .. })
            || self.format().plane_count() != format.plane_count()
        {
            // Measured for Y'CbCr (and grey) only.
            return Err(FrameError::Unsupported(
                "FFmpeg-compatible resize of a format other than planar Y'CbCr",
            ));
        }
        let mut out = Picture::zeroed(width, height, format)?;
        // FFmpeg's intermediate rows stop at 2^depth (measured at 8 and 10
        // bits): an overshoot of the horizontal pass above it is cut
        // before the vertical one.
        let order = Order::HorizontalFirst {
            max: 2f32.powi(i32::from(format.depth())),
        };
        for plane in 0..format.plane_count() {
            let (src_w, src_h) = plane_dims(self.format(), plane, self.width(), self.height())?;
            let (dst_w, dst_h) = plane_dims(format, plane, width, height)?;
            let h = ffmpeg_taps(src_w, dst_w, filter)?;
            let v = ffmpeg_taps(src_h, dst_h, filter)?;
            let element = format.element_bytes(plane);
            let sample = format.sample_bytes();
            for c in 0..element / sample {
                let source = self.source(plane, src_w, c * sample, element)?;
                let values = resample(&source, &h, &v, order)?;
                write_channel(&mut out, plane, dst_w, c * sample, element, &values)?;
            }
        }
        Ok(out)
    }

    /// Converts to [`PixelFormat::Rgb24`] at the same size, chroma
    /// upsampled from its own siting.
    pub fn to_rgb(&self, color: &ColorInfo) -> Result<Picture, FrameError> {
        self.resize_to_rgb(
            self.width(),
            self.height(),
            Filter::Bicubic,
            color,
            ChromaUpsampling::Full,
        )
    }

    /// Resizes to `width` × `height` and converts to
    /// [`PixelFormat::Rgb24`] in one pass: luma is resampled to the target
    /// size, and each chroma plane from its own size straight to its share
    /// of the target size (`chroma`), then every pixel is converted
    /// (`docs/design/thumbnails.md`).
    pub fn resize_to_rgb(
        &self,
        width: u32,
        height: u32,
        filter: Filter,
        color: &ColorInfo,
        chroma: ChromaUpsampling,
    ) -> Result<Picture, FrameError> {
        self.resize_to_rgb_with_parallelism(width, height, filter, color, chroma, true)
    }

    #[doc(hidden)]
    pub fn resize_to_rgb_single_thread(
        &self,
        width: u32,
        height: u32,
        filter: Filter,
        color: &ColorInfo,
        chroma: ChromaUpsampling,
    ) -> Result<Picture, FrameError> {
        if !matches!(
            self.format(),
            PixelFormat::Yuv {
                chroma: crate::Chroma::Cs420 | crate::Chroma::Mono,
                depth: 8,
            }
        ) {
            return Err(FrameError::Unsupported(
                "single-thread RGB conversion requires planar 8-bit 4:2:0 or monochrome",
            ));
        }
        self.resize_to_rgb_with_parallelism(width, height, filter, color, chroma, false)
    }

    /// [`Self::resize_to_rgb`], on the caller's thread alone unless
    /// `parallel`.
    #[doc(hidden)]
    pub fn resize_to_rgb_with_parallelism(
        &self,
        width: u32,
        height: u32,
        filter: Filter,
        color: &ColorInfo,
        chroma: ChromaUpsampling,
        parallel: bool,
    ) -> Result<Picture, FrameError> {
        let format = self.format();
        if let PixelFormat::SemiPlanar { .. } = format {
            return self
                .to_planar()?
                .resize_to_rgb_with_parallelism(width, height, filter, color, chroma, parallel);
        }
        if matches!(format, PixelFormat::Rgb24 | PixelFormat::Rgba) {
            let resized = self.resize(width, height, filter, None)?;
            return if format == PixelFormat::Rgb24 {
                Ok(resized)
            } else {
                resized.drop_alpha()
            };
        }
        let mut out = Picture::zeroed(width, height, PixelFormat::Rgb24)?;
        let unscaled = width == self.width() && height == self.height();
        if chroma != ChromaUpsampling::Full && self.unscaled_to_rgb(color, RgbLayout::Rgb, &mut out)
        {
            return Ok(out);
        }
        let compatible =
            chroma != ChromaUpsampling::Full && !matches!(format, PixelFormat::Gbr { .. });
        let siting = (color.chroma_location)
            .unwrap_or(ChromaLocation::Left)
            .offsets();
        let (sx, sy) = subsampling(format);
        let lw = f64::from(self.width()) / f64::from(width);
        let lh = f64::from(self.height()) / f64::from(height);
        let (dst_w, dst_h) = (to_usize(width)?, to_usize(height)?);
        // FFmpeg shows one chroma sample on two output pixels, but not at an
        // odd output width or from chroma of the full width.
        let wide = dst_w % 2 != 0 || (sx == 0 && format.plane_count() > 1);
        let scaled = compatible && !unscaled;
        let turn = match chroma {
            ChromaUpsampling::FfmpegShared(turn) if scaled => Some(turn),
            _ => None,
        };
        let shared = turn.is_some();
        let turned = turn.is_some_and(|turn| !turn.is_upright());
        // At an odd size turned around, the first position has a sample of its own.
        let (left, top) = turn.unwrap_or_default().reverses();
        let left = usize::from(left && dst_w % 2 != 0);
        let top = usize::from(top && dst_h % 2 != 0);
        let chroma_w = if shared || (scaled && !wide) {
            dst_w.div_ceil(2)
        } else {
            dst_w
        };
        // Chroma between rows is kept unrounded until the conversion.
        let between = compatible && unscaled && dst_h % 2 != 0;
        // Chroma at every pixel is resampled in two parts, which take the room
        // of chroma at every second one.
        let parts = if !shared && !between && chroma_w == dst_w {
            2
        } else {
            1
        };
        let part_h = dst_h.div_ceil(parts);
        let sample = format.sample_bytes();
        let mut whole: Vec<Vec<f64>> = Vec::new();
        let mut luma = Vec::new();
        let mut narrow = Vec::new();
        for plane in 0..format.plane_count() {
            let (fx, fy) = if plane == 0 { (0, 0) } else { (sx, sy) };
            let (src_w, src_h) = plane_dims(format, plane, self.width(), self.height())?;
            let (h, v) = if plane == 0 || !compatible {
                (
                    axis_taps(src_w, dst_w, lw, fx, siting.0, false, filter)?,
                    axis_taps(src_h, dst_h, lh, fy, siting.1, false, filter)?,
                )
            } else if unscaled {
                let odd = (dst_w % 2 != 0, dst_h % 2 != 0);
                (
                    if odd == (true, true) {
                        ffmpeg_taps(src_w, dst_w, filter)?
                    } else {
                        nearest_taps(dst_w, fx)?
                    },
                    if odd.1 {
                        ffmpeg_taps(src_h, dst_h, filter)?
                    } else {
                        nearest_taps(dst_h, fy)?
                    },
                )
            } else if shared {
                (
                    shared_taps(src_w, dst_w, left, fx > 0 && !turned, filter)?,
                    shared_taps(src_h, dst_h, top, fy > 0 && !turned, filter)?,
                )
            } else {
                (
                    ffmpeg_taps(src_w, chroma_w, filter)?,
                    ffmpeg_taps(src_h, dst_h, filter)?,
                )
            };
            let source = self.source(plane, src_w, 0, sample)?;
            if between && plane != 0 {
                whole.push(resample_whole(&source, &h, &v)?);
                continue;
            }
            if plane == 0 {
                let order = Order::VerticalFirst;
                luma = resample_with_parallelism(&source, &h, &v, order, parallel)?;
            } else {
                narrow.push((source, h, v, Vec::new()));
            }
        }
        let matrix = if let PixelFormat::Gbr { .. } = format {
            Matrix::Identity
        } else {
            Matrix::from_code(color.matrix)
        };
        let levels = Levels::new(format.depth(), color.full_range.unwrap_or(false));
        // Monochrome has no chroma planes: neutral chroma.
        let mid = f64::from(1u16 << (format.depth().clamp(8, 16) - 1));
        let mut lines = [Vec::new(), Vec::new()];
        let line_w = if left == 0 { chroma_w } else { dst_w };
        for line in &mut lines {
            line.try_reserve_exact(line_w)
                .map_err(|_| FrameError::OutOfMemory)?;
            line.resize(line_w, mid);
        }
        let step = if line_w == dst_w { 1 } else { 2 };
        for y in 0..dst_h {
            if y % part_h == 0 {
                for (_, _, _, rows) in &mut narrow {
                    *rows = Vec::new();
                }
                for (source, h, v, rows) in &mut narrow {
                    let v = v.chunks(part_h).nth(y / part_h).unwrap_or_default();
                    let order = Order::VerticalFirst;
                    *rows = resample_with_parallelism(source, h, v, order, parallel)?;
                }
            }
            let row = y % part_h;
            let row = if shared { (row + top) / 2 } else { row };
            let range = row * chroma_w..(row + 1) * chroma_w;
            for (plane, line) in lines.iter_mut().enumerate() {
                if let Some(row) = whole.get(plane).and_then(|p| p.get(range.clone())) {
                    line.copy_from_slice(row);
                } else if let Some(row) = (narrow.get(plane)).and_then(|p| p.3.get(range.clone())) {
                    if left == 0 {
                        for (to, from) in line.iter_mut().zip(row) {
                            *to = f64::from(*from);
                        }
                    } else {
                        let twice = row.iter().flat_map(|sample| [sample; 2]).skip(left);
                        for (to, from) in line.iter_mut().zip(twice) {
                            *to = f64::from(*from);
                        }
                    }
                }
            }
            let [cb, cr] = &lines;
            let line = (luma.get(y * dst_w..(y + 1) * dst_w))
                .ok_or(FrameError::InvalidGeometry("short luma plane"))?;
            if let Some(row) = out.row_mut(0, y) {
                row_to_rgb8(matrix, levels, (line, cb, cr), step, row);
            }
        }
        Ok(out)
    }

    /// Fills `out`, an RGB picture of the same size, with the samples that
    /// [`Self::resize_to_rgb`] gives in [`ChromaUpsampling::FfmpegCompatible`],
    /// laid out as `layout` says, where each chroma sample is repeated over the pixels it covers and
    /// every sample has 8 bits. `false` elsewhere, with `out` as it was.
    #[doc(hidden)]
    pub fn unscaled_to_rgb(&self, color: &ColorInfo, layout: RgbLayout, out: &mut Picture) -> bool {
        let format = self.format();
        let size = (self.width(), self.height());
        if !matches!(format, PixelFormat::Yuv { depth: 8, .. })
            || size.1 % 2 != 0
            || (out.width(), out.height(), out.format()) != (size.0, size.1, PixelFormat::Rgb24)
        {
            return false;
        }
        let levels = Levels::new(8, color.full_range.unwrap_or(false));
        let matrix = Matrix::from_code(color.matrix);
        let Some(mut lookup) = Lookup::new(matrix, levels) else {
            return false;
        };
        // Shared rows are copied before the first write, which can lack memory.
        if out.row_mut(0, 0).is_none() {
            return false;
        }
        let (sx, sy) = subsampling(format);
        fn span(row: Option<&[u8]>, start: usize) -> Option<&[u8]> {
            let row = row?.get(start..)?;
            Some(row.get(..SPAN).unwrap_or(row))
        }
        let (width, rows) = (self.row(0, 0).map_or(0, <[u8]>::len), self.rows(0).count());
        // Monochrome has no chroma planes: neutral chroma for every span.
        lookup.chroma(&[128; SPAN], &[128; SPAN], 1);
        for top in (0..rows).step_by(1 << sy) {
            for start in (0..width).step_by(SPAN) {
                let chroma = |plane| span(self.row(plane, top >> sy), start >> sx);
                if let (Some(cb), Some(cr)) = (chroma(1), chroma(2)) {
                    lookup.chroma(cb, cr, 1 << sx);
                }
                for y in top..rows.min(top + (1 << sy)) {
                    let to = match layout {
                        RgbLayout::Rgb | RgbLayout::Bgr => y,
                        RgbLayout::Bitmap => rows - 1 - y,
                    };
                    let luma = span(self.row(0, y), start).unwrap_or_default();
                    let out = (out.row_mut(0, to)).and_then(|row| row.get_mut(3 * start..));
                    lookup.row(luma, layout != RgbLayout::Rgb, out.unwrap_or_default());
                }
            }
        }
        true
    }

    fn drop_alpha(&self) -> Result<Picture, FrameError> {
        let mut out = Picture::zeroed(self.width(), self.height(), PixelFormat::Rgb24)?;
        let (rows, _) = self
            .plane_rows(0)
            .ok_or(FrameError::InvalidGeometry("no plane"))?;
        for y in 0..rows {
            let src = self
                .row(0, y)
                .ok_or(FrameError::InvalidGeometry("short plane"))?;
            if let Some(dst) = out.row_mut(0, y) {
                for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                    d.copy_from_slice(s.get(..3).unwrap_or(&[0, 0, 0]));
                }
            }
        }
        Ok(out)
    }

    fn to_semi_planar(&self) -> Result<Picture, FrameError> {
        let PixelFormat::Yuv { depth, .. } = self.format() else {
            return Err(FrameError::Unsupported("not planar Y'CbCr"));
        };
        let format = PixelFormat::SemiPlanar { depth };
        let bytes = format.sample_bytes();
        let shift = if bytes == 2 { 16 - u32::from(depth) } else { 0 };
        let (w, h) = (self.width(), self.height());
        let (luma_rows, luma_bytes) = self
            .plane_rows(0)
            .ok_or(FrameError::InvalidGeometry("no luma plane"))?;
        let mut luma = zeros(luma_rows * luma_bytes)?;
        for (dst, src) in luma.chunks_exact_mut(luma_bytes.max(1)).zip(self.rows(0)) {
            for (d, s) in dst.chunks_exact_mut(bytes).zip(src.chunks_exact(bytes)) {
                shift_sample(s, d, shift);
            }
        }
        let (crows, cbytes) = self
            .plane_rows(1)
            .ok_or(FrameError::InvalidGeometry("no chroma plane"))?;
        let mut chroma = zeros(crows * cbytes * 2)?;
        for (y, dst) in chroma.chunks_exact_mut((cbytes * 2).max(1)).enumerate() {
            let (cb, cr) = (self.row(1, y), self.row(2, y));
            let (Some(cb), Some(cr)) = (cb, cr) else {
                continue;
            };
            for ((pair, b), r) in dst
                .chunks_exact_mut(2 * bytes)
                .zip(cb.chunks_exact(bytes))
                .zip(cr.chunks_exact(bytes))
            {
                let (pb, pr) = pair.split_at_mut(bytes);
                shift_sample(b, pb, shift);
                shift_sample(r, pr, shift);
            }
        }
        Picture::new(
            w,
            h,
            format,
            vec![Plane::new(luma, luma_bytes), Plane::new(chroma, cbytes * 2)],
        )
    }

    fn source(
        &self,
        plane: usize,
        width: usize,
        offset: usize,
        element: usize,
    ) -> Result<Source<'_>, FrameError> {
        let format = self.format();
        let shift = match format {
            PixelFormat::SemiPlanar { depth } if depth > 8 => 16 - u32::from(depth),
            _ => 0,
        };
        let (height, _) = self
            .plane_rows(plane)
            .ok_or(FrameError::InvalidGeometry("no such plane"))?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(height)
            .map_err(|_| FrameError::OutOfMemory)?;
        rows.extend(self.rows(plane));
        Ok(Source {
            rows,
            width,
            channel: Channel {
                element,
                offset,
                sample: format.sample_bytes(),
                shift,
            },
        })
    }
}

/// How chroma reaches each output pixel in [`Picture::resize_to_rgb`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChromaUpsampling {
    /// Each chroma plane is resampled from its own siting (the colour
    /// description's chroma location, left when unknown) straight to every
    /// output pixel.
    Full,
    /// As FFmpeg's default scaler converts to RGB, measured as a black box
    /// (`docs/design/thumbnails.md`): chroma is taken as centred whatever
    /// the stream signals and placed on its plane's own grid, as
    /// [`ChromaSiting::FfmpegCompatible`] does. From 4:2:0 and 4:2:2 at an
    /// even output width it is resampled to half that width and the full
    /// output height, and each chroma sample is shown on two output pixels;
    /// otherwise it is resampled to every output pixel. At the source size,
    /// each chroma sample is repeated over the pixels it covers, but an odd
    /// height resamples chroma between rows, and an odd width with it also
    /// between columns.
    #[default]
    FfmpegCompatible,
    /// The same at the source size. Elsewhere each chroma sample is shown on
    /// two by two output pixels, for an image that is then turned this way and
    /// stored in 4:2:0: FFmpeg scales chroma to that size at once and not first
    /// to every pixel.
    FfmpegShared(Orientation),
}

/// Where the chroma samples of [`Picture::resize_with`] sit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromaSiting {
    /// As FFmpeg's default `scale` filter resizes to the same pixel format,
    /// measured as a black box (`docs/design/thumbnails.md`, "Y'CbCr to
    /// Y'CbCr"): each plane is resampled on its own grid, from its own size
    /// to its own share of the new size, with sample centres aligned, which
    /// takes chroma as centred whatever the stream signals. FFmpeg's
    /// position step (a multiple of 2^-16), its edges (a few far taps
    /// before the first sample are dropped when the bicubic enlarges) and
    /// its intermediate rows (horizontal pass first, cut at 2^depth) are
    /// followed too. Planar Y'CbCr (and NV12, through planar) only; other
    /// formats give [`FrameError::Unsupported`].
    FfmpegCompatible,
    /// From the given chroma location (left when `None`), mapped through
    /// the luma grid, with every edge clamped.
    Location(Option<ChromaLocation>),
}

/// Taps of [`ChromaSiting::FfmpegCompatible`] from `src` samples to `dst`:
/// sample centres aligned on the axis's own grid, stepping by
/// `src / dst` rounded to a multiple of 2^-16 as FFmpeg's scaler steps
/// (measured: without the rounding, positions drift apart by up to a
/// hundredth of a sample across a 1080p row), and FFmpeg's edges.
fn ffmpeg_taps(src: usize, dst: usize, filter: Filter) -> Result<Vec<Taps>, FrameError> {
    let (s, d) = (
        u64::try_from(src).map_err(|_| FrameError::InvalidGeometry("size does not fit"))?,
        u64::try_from(dst.max(1)).map_err(|_| FrameError::InvalidGeometry("size does not fit"))?,
    );
    // `s` is a plane size, below 2^32, so `s << 16` fits.
    // At least 2^-16: enlarging more than 2^17 times would round it to 0.
    let fixed = (((s << 16) + d / 2) / d).max(1);
    // Below 2^48: exact in an f64.
    #[allow(clippy::cast_precision_loss)]
    let step = fixed as f64 / 65536.0;
    taps(src, dst, step, filter, Edge::FfmpegCompatible, |i| {
        (index_f64(i) + 0.5) * step - 0.5
    })
}

/// Taps of [`ChromaUpsampling::FfmpegShared`]: from `src` samples to one for
/// each two of `dst` output positions. With `alone` 1, the first position of an
/// odd `dst` has one of its own instead of the last. The sample is taken from
/// the middle of its positions, or with `own_grid` as if `dst` were even, as
/// FFmpeg does with subsampled chroma that isn't turned.
fn shared_taps(
    src: usize,
    dst: usize,
    alone: usize,
    own_grid: bool,
    filter: Filter,
) -> Result<Vec<Taps>, FrameError> {
    let pairs = dst.div_ceil(2);
    if own_grid || dst % 2 == 0 {
        return ffmpeg_taps(src, pairs, filter);
    }
    let step = index_f64(src) / index_f64(dst);
    let edge = Edge::FfmpegCompatible;
    taps(src, pairs, 2.0 * step, filter, edge, |i| {
        let start = (2 * i).saturating_sub(alone);
        let end = (2 * i + 2 - alone).min(dst);
        index_f64(start + end) / 2.0 * step - 0.5
    })
}

/// Each output position reads the source sample `i >> shift`.
fn nearest_taps(dst: usize, shift: u32) -> Result<Vec<Taps>, FrameError> {
    let mut out = Vec::new();
    out.try_reserve_exact(dst)
        .map_err(|_| FrameError::OutOfMemory)?;
    for i in 0..dst {
        let mut weights = Vec::new();
        weights
            .try_reserve_exact(1)
            .map_err(|_| FrameError::OutOfMemory)?;
        weights.push(1.0);
        out.push(Taps {
            start: i >> shift,
            weights,
        });
    }
    Ok(out)
}

/// Taps for one axis of one plane. `step` is source luma samples per
/// output luma sample, `shift` the plane's subsampling on this axis and
/// `siting` the chroma location's offset in luma samples. With
/// `subsampled_output`, output positions are the output plane's own
/// (subsampled) samples; without, every output sample is a luma sample.
fn axis_taps(
    src: usize,
    dst: usize,
    step: f64,
    shift: u32,
    siting: f64,
    subsampled_output: bool,
    filter: Filter,
) -> Result<Vec<Taps>, FrameError> {
    if shift == 0 {
        return taps(src, dst, step, filter, Edge::Clamp, |i| {
            (index_f64(i) + 0.5) * step - 0.5
        });
    }
    let factor = f64::from(1u32 << shift);
    let off = siting;
    if subsampled_output {
        // Output chroma sample i sits at output luma position
        // factor·i + off; map it to source luma, then to source chroma.
        taps(src, dst, step, filter, Edge::Clamp, |i| {
            let u = factor * index_f64(i) + off;
            ((u + 0.5) * step - 0.5 - off) / factor
        })
    } else {
        taps(src, dst, step / factor, filter, Edge::Clamp, |i| {
            ((index_f64(i) + 0.5) * step - 0.5 - off) / factor
        })
    }
}

#[inline]
fn index_f64(i: usize) -> f64 {
    // Picture sizes are at most 2^32, exact in an f64.
    #[allow(clippy::cast_precision_loss)]
    let x = i as f64;
    x
}

fn subsampling(format: PixelFormat) -> (u32, u32) {
    format.chroma().map_or((0, 0), crate::Chroma::shifts)
}

fn plane_dims(
    format: PixelFormat,
    plane: usize,
    width: u32,
    height: u32,
) -> Result<(usize, usize), FrameError> {
    let (w, h) = format
        .plane_size(plane, width, height)
        .ok_or(FrameError::InvalidGeometry("no such plane"))?;
    Ok((to_usize(w)?, to_usize(h)?))
}

fn to_usize(v: u32) -> Result<usize, FrameError> {
    usize::try_from(v).map_err(|_| FrameError::InvalidGeometry("size does not fit"))
}

fn write_channel(
    out: &mut Picture,
    plane: usize,
    width: usize,
    offset: usize,
    element: usize,
    values: &[f32],
) -> Result<(), FrameError> {
    let format = out.format();
    let sample = format.sample_bytes();
    let max = f32::from(u16::MAX >> (16 - u32::from(format.depth().clamp(8, 16))));
    let (rows, _) = out
        .plane_rows(plane)
        .ok_or(FrameError::InvalidGeometry("no such plane"))?;
    for y in 0..rows {
        let Some(row) = out.row_mut(plane, y) else {
            continue;
        };
        let line = values
            .get(y * width..(y + 1) * width)
            .ok_or(FrameError::InvalidGeometry("short resampled plane"))?;
        for (e, v) in row.chunks_exact_mut(element).zip(line) {
            let clamped = (v + 0.5).clamp(0.0, max);
            // In 0..=max after the clamp.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let s = clamped as u16;
            if let Some(dst) = e.get_mut(offset..offset + sample) {
                if sample == 1 {
                    dst.copy_from_slice(&[s.to_le_bytes()[0]]);
                } else {
                    dst.copy_from_slice(&s.to_le_bytes());
                }
            }
        }
    }
    Ok(())
}

/// Copies samples, shifting 16-bit ones right by `shift`.
fn copy_samples(src: &[u8], dst: &mut [u8], bytes: usize, shift: u32) {
    if bytes == 1 || shift == 0 {
        let n = dst.len().min(src.len());
        if let (Some(d), Some(s)) = (dst.get_mut(..n), src.get(..n)) {
            d.copy_from_slice(s);
        }
        return;
    }
    for (d, s) in dst.chunks_exact_mut(2).zip(src.chunks_exact(2)) {
        if let [a, b] = s {
            let v = u16::from_le_bytes([*a, *b]) >> shift;
            d.copy_from_slice(&v.to_le_bytes());
        }
    }
}

/// Copies one sample, shifting a 16-bit one left by `shift`.
fn shift_sample(src: &[u8], dst: &mut [u8], shift: u32) {
    match (src, dst) {
        ([a, b], [c, d]) => {
            let v = u16::from_le_bytes([*a, *b]) << shift;
            let [x, y] = v.to_le_bytes();
            *c = x;
            *d = y;
        }
        ([a], [c]) => *c = *a,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Chroma;

    fn gradient(w: u32, h: u32, format: PixelFormat) -> Picture {
        let mut p = Picture::zeroed(w, h, format).expect("picture");
        for plane in 0..format.plane_count() {
            let (rows, _) = p.plane_rows(plane).expect("rows");
            for y in 0..rows {
                let row = p.row_mut(plane, y).expect("row");
                for (x, b) in row.iter_mut().enumerate() {
                    *b = ((x * 7 + y * 13 + plane * 50) % 251) as u8;
                }
            }
        }
        p
    }

    #[test]
    fn crop_and_alignment() {
        let p = gradient(16, 8, PixelFormat::YUV420P);
        let c = p
            .crop(Rect {
                x: 2,
                y: 4,
                width: 5,
                height: 3,
            })
            .expect("crop");
        assert_eq!((c.width(), c.height()), (5, 3));
        assert_eq!(c.row(0, 0), p.row(0, 4).map(|r| &r[2..7]));
        assert_eq!(c.row(1, 1), p.row(1, 3).map(|r| &r[1..4]));
        assert!(
            p.crop(Rect {
                x: 1,
                y: 0,
                width: 2,
                height: 2
            })
            .is_err()
        );
        assert!(
            p.crop(Rect {
                x: 10,
                y: 0,
                width: 7,
                height: 2
            })
            .is_err()
        );
    }

    #[test]
    fn four_quarter_turns_are_identity() {
        for format in [
            PixelFormat::YUV420P,
            PixelFormat::Rgb24,
            PixelFormat::Yuv {
                chroma: Chroma::Cs444,
                depth: 10,
            },
            PixelFormat::SemiPlanar { depth: 8 },
        ] {
            let p = gradient(6, 4, format);
            let mut r = p.clone();
            for _ in 0..4 {
                r = r.rotate(1).expect("rotate");
            }
            assert_eq!(r, p, "{format:?}");
            let half = p.rotate(2).expect("rotate");
            assert_eq!(half.rotate(2).expect("rotate"), p);
        }
        let q = gradient(3, 2, PixelFormat::Rgb24)
            .rotate(1)
            .expect("rotate");
        assert_eq!((q.width(), q.height()), (2, 3));
        // The bottom-left pixel becomes the top-left one.
        let src = gradient(3, 2, PixelFormat::Rgb24);
        assert_eq!(q.row(0, 0).map(|r| &r[..3]), src.row(0, 1).map(|r| &r[..3]));
        let y422 = gradient(
            4,
            4,
            PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                depth: 8,
            },
        );
        assert!(y422.rotate(1).is_err());
        assert!(y422.rotate(2).is_ok());
    }

    #[test]
    fn semi_planar_round_trip() {
        let p = gradient(6, 4, PixelFormat::YUV420P);
        let sp = p.to_semi_planar().expect("semi-planar");
        assert_eq!(sp.to_planar().expect("planar"), p);
    }

    #[test]
    fn resize_identity_and_flat() {
        let p = gradient(16, 8, PixelFormat::YUV420P);
        let same = p.resize(16, 8, Filter::Bicubic, None).expect("resize");
        assert_eq!(same, p);
        let mut flat = Picture::zeroed(64, 32, PixelFormat::YUV420P).expect("picture");
        for plane in 0..3 {
            let (rows, _) = flat.plane_rows(plane).expect("rows");
            for y in 0..rows {
                flat.row_mut(plane, y).expect("row").fill(100);
            }
        }
        for filter in [Filter::Bilinear, Filter::Bicubic, Filter::Area] {
            for siting in [ChromaSiting::Location(None), ChromaSiting::FfmpegCompatible] {
                let small = flat.resize_with(13, 7, filter, siting).expect("resize");
                assert!(small.rows(0).all(|r| r.iter().all(|v| *v == 100)));
                assert!(small.rows(2).all(|r| r.iter().all(|v| *v == 100)));
            }
        }
        let same = p
            .resize_with(16, 8, Filter::Bicubic, ChromaSiting::FfmpegCompatible)
            .expect("resize");
        assert_eq!(same, p);
        let sp = p.to_semi_planar().expect("semi-planar");
        let resized = sp
            .resize_with(8, 4, Filter::Bicubic, ChromaSiting::FfmpegCompatible)
            .expect("resize");
        let planar = p
            .resize_with(8, 4, Filter::Bicubic, ChromaSiting::FfmpegCompatible)
            .expect("resize");
        assert_eq!(resized.to_planar().expect("planar"), planar);
    }

    /// Over a ramp, each sample is the middle of the positions that share it.
    #[test]
    fn shared_taps_sit_in_the_middle_of_their_pixels() {
        for dst in [8, 9] {
            let taps = shared_taps(dst, dst, 0, false, Filter::Bilinear).expect("taps");
            assert_eq!(taps.len(), dst.div_ceil(2));
            for (i, tap) in taps.iter().enumerate().skip(1).take(taps.len() - 2) {
                let mean: f32 = (tap.start..)
                    .zip(&tap.weights)
                    .map(|(at, w)| at as f32 * w)
                    .sum();
                let middle = 2.0 * i as f32 + 0.5;
                assert!((mean - middle).abs() < 1e-3, "{dst} {i}: {mean}");
            }
        }
        // The last position of an odd size has a sample of its own.
        let last = shared_taps(9, 9, 0, false, Filter::Bilinear)
            .expect("taps")
            .pop();
        let own = Taps {
            start: 7,
            weights: vec![0.25, 0.75],
        };
        assert_eq!(last, Some(own));
        // Subsampled chroma stays on its own grid, as in FFmpeg.
        let own = ffmpeg_taps(5, 5, Filter::Bicubic).expect("taps");
        let shared = shared_taps(5, 9, 0, true, Filter::Bicubic).expect("taps");
        assert_eq!(shared, own);
    }

    /// Chroma that differs only between rows, or only between columns, comes out
    /// the same at one column or row as at two.
    #[test]
    fn shared_chroma_keeps_its_ramp_at_one_column_and_one_row() {
        let ramp = |down: bool| {
            let mut picture = Picture::zeroed(32, 32, PixelFormat::YUV420P).expect("picture");
            for plane in 0..3 {
                for y in 0..32 >> usize::from(plane > 0) {
                    let row = picture.row_mut(plane, y).expect("row");
                    for (x, value) in row.iter_mut().enumerate() {
                        let at = if down { y } else { x };
                        *value = if plane == 1 { 64 + 8 * at as u8 } else { 128 };
                    }
                }
            }
            picture
        };
        for turn in [Orientation::UPRIGHT, Orientation::clockwise(2)] {
            let shrink = |down, width, height| {
                let chroma = ChromaUpsampling::FfmpegShared(turn);
                (ramp(down))
                    .resize_to_rgb(
                        width,
                        height,
                        Filter::Bicubic,
                        &ColorInfo::default(),
                        chroma,
                    )
                    .expect("resize")
            };
            for (one, two) in [
                (shrink(true, 1, 32), shrink(true, 2, 32)),
                (shrink(false, 32, 1), shrink(false, 32, 2)),
            ] {
                for (one, two) in one.rows(0).zip(two.rows(0)) {
                    assert_eq!(Some(one), two.get(..one.len()), "{turn:?}");
                }
            }
        }
    }

    /// Two by two pixels of the picture as shown share their chroma, from its
    /// top left corner on, and it is near that of a picture turned as 4:4:4.
    #[test]
    fn shared_chroma_follows_the_turn() {
        for chroma in [Chroma::Cs422, Chroma::Cs420] {
            follows_the_turn(chroma);
        }
    }

    fn follows_the_turn(chroma: Chroma) {
        let format = PixelFormat::Yuv { chroma, depth: 8 };
        let down = chroma.shifts().1;
        let mut picture = Picture::zeroed(32, 32, format).expect("picture");
        for plane in 0..3 {
            for y in 0..32 >> if plane > 0 { down } else { 0 } {
                for (x, value) in (picture.row_mut(plane, y).expect("row").iter_mut()).enumerate() {
                    *value = if plane > 0 {
                        (75 + 5 * x + y) as u8
                    } else {
                        128
                    };
                }
            }
        }
        let turns = (0..4).flat_map(|quarters| {
            [false, true].map(|mirrored| Orientation::from_message(mirrored, false, quarters << 14))
        });
        for turn in turns {
            let turn = turn.expect("a quarter turn");
            for (width, height) in [(9, 7), (9, 8), (8, 7)] {
                let chroma = ChromaUpsampling::FfmpegShared(turn);
                let shown = picture
                    .resize_to_rgb(
                        width,
                        height,
                        Filter::Bicubic,
                        &ColorInfo::default(),
                        chroma,
                    )
                    .and_then(|rgb| rgb.oriented(turn))
                    .expect("resize");
                let rows: Vec<Vec<&[u8]>> =
                    shown.rows(0).map(|row| row.chunks(3).collect()).collect();
                let mut colours: std::collections::BTreeSet<&[u8]> = [].into();
                for pair in rows.chunks(2) {
                    for at in (0..pair[0].len()).step_by(2) {
                        let block = pair.iter().flat_map(|row| row.iter().skip(at).take(2));
                        let block: std::collections::BTreeSet<_> = block.collect();
                        assert_eq!(block.len(), 1, "{turn:?} {width}x{height}");
                        colours.extend(block.into_iter().copied());
                    }
                }
                assert!(colours.len() > 10, "{turn:?} {width}x{height}");
                let first = picture
                    .with_chroma(Chroma::Cs444)
                    .and_then(|whole| whole.oriented(turn))
                    .and_then(|whole| {
                        whole.resize_to_rgb(
                            shown.width(),
                            shown.height(),
                            Filter::Bicubic,
                            &ColorInfo::default(),
                            ChromaUpsampling::FfmpegShared(Orientation::UPRIGHT),
                        )
                    })
                    .expect("turned first");
                let furthest = (shown.rows(0).flatten().zip(first.rows(0).flatten()))
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                // The upright picture keeps FFmpeg's place for subsampled chroma.
                assert!(
                    turn.is_upright() || furthest <= Some(2),
                    "{turn:?} {width}x{height}: {furthest:?}"
                );
            }
        }
    }

    /// Weights of FFmpeg's default scaler, measured as a black box: 16-bit
    /// grey, one impulse per source column (`docs/design/thumbnails.md`,
    /// "Y'CbCr to Y'CbCr").
    #[test]
    fn ffmpeg_taps_match_measured_weights() {
        let check = |src: usize, dst: usize, i: usize, start: usize, want: &[f32]| {
            let t = ffmpeg_taps(src, dst, Filter::Bicubic).expect("taps");
            let tap = &t[i];
            assert_eq!(tap.start, start, "{src}->{dst} position {i}");
            assert_eq!(tap.weights.len(), want.len(), "{src}->{dst} position {i}");
            for (w, m) in tap.weights.iter().zip(want) {
                assert!((w - m).abs() < 2e-4, "{src}->{dst} {i}: {:?}", tap.weights);
            }
        };
        // Enlarging by 2: the interior is Keys' cubic, a = -0.6.
        check(16, 32, 4, 0, &[-0.0281, 0.2407, 0.8718, -0.0844]);
        // The left edge: a tap before sample 0 within 1.5 is read from
        // sample 0, a farther one is dropped before normalizing.
        check(16, 32, 0, 0, &[1.0821, -0.0821]);
        check(16, 32, 1, 0, &[0.7875, 0.2407, -0.0281]);
        check(16, 32, 2, 0, &[0.2341, 0.8480, -0.0821]);
        // The right edge clamps.
        check(16, 32, 29, 13, &[-0.0844, 0.8718, 0.2125]);
        check(16, 32, 31, 14, &[-0.0844, 1.0844]);
        // At 1.5 exactly, the 2^-16 step decides: dropped for 8 -> 12
        // (step rounded up), kept for 16 -> 40 (rounded down).
        check(8, 12, 1, 0, &[0.5349, 0.5349, -0.0698]);
        check(16, 40, 2, 0, &[0.5000, 0.5750, -0.0750]);
        // Shrinking by 2 stretches the kernel; the edges clamp.
        check(32, 16, 0, 0, &[0.5000, 0.4359, 0.1204, -0.0422, -0.0140]);
        check(
            32,
            16,
            1,
            0,
            &[-0.0563, 0.1204, 0.4359, 0.4359, 0.1204, -0.0422, -0.0140],
        );
    }

    /// Three rows from two chroma samples: the middle row is halfway
    /// between them, so interpolation would weigh them equally. FFmpeg
    /// filters fewer samples on short axes, and here takes the nearest.
    #[test]
    fn short_axes_filter_fewer_samples() {
        let rows = |src: usize, dst: usize| -> Vec<(usize, Vec<f32>)> {
            let taps = ffmpeg_taps(src, dst, Filter::Bicubic).expect("taps");
            taps.into_iter().map(|t| (t.start, t.weights)).collect()
        };
        let one = |start| (start, vec![1.0]);
        assert_eq!(rows(2, 3), [one(0), one(1), one(1)]);
        assert_eq!(rows(3, 5), [one(0), one(0), one(1), one(2), one(2)]);
        // Measured with 16-bit impulses: a window of two samples of four,
        // three of five and four of six.
        for (src, dst, i, start, want) in [
            (4, 7, 3, 1, vec![0.5, 0.5]),
            (5, 9, 3, 0, vec![-0.0772, 0.6087, 0.4685]),
            (6, 11, 1, 0, vec![0.7368, 0.3013, -0.0380]),
        ] {
            let (at, weights) = &rows(src, dst)[i];
            assert_eq!((*at, weights.len()), (start, want.len()), "{weights:?}");
            for (w, m) in weights.iter().zip(want) {
                assert!((w - m).abs() < 5e-4, "{src}->{dst} {i}: {weights:?}");
            }
        }
    }

    #[test]
    fn single_thread_rgb_matches_native_for_profile_pictures() {
        for chroma in [Chroma::Cs420, Chroma::Mono] {
            let format = PixelFormat::Yuv { chroma, depth: 8 };
            for (sw, sh, dw, dh) in [
                (1, 1, 7, 5),
                (1, 43, 37, 1),
                (43, 1, 1, 37),
                (17, 9, 11, 7),
                (9, 17, 7, 11),
                (33, 21, 33, 21),
                (1024, 1024, 512, 512),
            ] {
                let picture = gradient(sw, sh, format);
                for filter in [Filter::Bilinear, Filter::Bicubic, Filter::Area] {
                    for upsampling in [ChromaUpsampling::Full, ChromaUpsampling::FfmpegCompatible] {
                        let native = picture
                            .resize_to_rgb(dw, dh, filter, &ColorInfo::default(), upsampling)
                            .expect("native RGB");
                        let serial = picture
                            .resize_to_rgb_single_thread(
                                dw,
                                dh,
                                filter,
                                &ColorInfo::default(),
                                upsampling,
                            )
                            .expect("single-thread RGB");
                        assert_eq!(
                            serial, native,
                            "{sw}x{sh}->{dw}x{dh} {filter:?} {upsampling:?}"
                        );
                    }
                }
            }
            let picture = gradient(17, 9, format);
            for turns in 0..4 {
                let rotated = picture.rotate(turns).expect("rotate");
                for filter in [Filter::Bilinear, Filter::Bicubic, Filter::Area] {
                    for upsampling in [ChromaUpsampling::Full, ChromaUpsampling::FfmpegCompatible] {
                        let native = rotated
                            .resize_to_rgb(13, 7, filter, &ColorInfo::default(), upsampling)
                            .expect("native RGB");
                        let serial = rotated
                            .resize_to_rgb_single_thread(
                                13,
                                7,
                                filter,
                                &ColorInfo::default(),
                                upsampling,
                            )
                            .expect("single-thread RGB");
                        assert_eq!(serial, native, "rotation {turns} {filter:?} {upsampling:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn single_thread_rgb_keeps_colour_and_chroma_siting() {
        let picture = gradient(19, 31, PixelFormat::YUV420P);
        for location in [
            ChromaLocation::Left,
            ChromaLocation::Center,
            ChromaLocation::TopLeft,
            ChromaLocation::Top,
            ChromaLocation::BottomLeft,
            ChromaLocation::Bottom,
        ] {
            for matrix in [1, 5, 9] {
                for full_range in [false, true] {
                    let color = ColorInfo {
                        matrix: Some(matrix),
                        full_range: Some(full_range),
                        chroma_location: Some(location),
                        ..ColorInfo::default()
                    };
                    for filter in [Filter::Bilinear, Filter::Bicubic, Filter::Area] {
                        for upsampling in
                            [ChromaUpsampling::Full, ChromaUpsampling::FfmpegCompatible]
                        {
                            let native = picture
                                .resize_to_rgb(37, 13, filter, &color, upsampling)
                                .expect("native RGB");
                            let serial = picture
                                .resize_to_rgb_single_thread(37, 13, filter, &color, upsampling)
                                .expect("single-thread RGB");
                            assert_eq!(serial, native);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn single_thread_rgb_refuses_formats_outside_the_profile() {
        for format in [
            PixelFormat::Rgb24,
            PixelFormat::Rgba,
            PixelFormat::SemiPlanar { depth: 8 },
            PixelFormat::Yuv {
                chroma: Chroma::Cs420,
                depth: 10,
            },
            PixelFormat::Yuv {
                chroma: Chroma::Cs422,
                depth: 8,
            },
            PixelFormat::Yuv {
                chroma: Chroma::Cs444,
                depth: 8,
            },
        ] {
            let picture = gradient(7, 5, format);
            assert!(matches!(
                picture.resize_to_rgb_single_thread(
                    3,
                    2,
                    Filter::Bicubic,
                    &ColorInfo::default(),
                    ChromaUpsampling::FfmpegCompatible,
                ),
                Err(FrameError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn rgb_has_the_same_bytes_on_every_machine() {
        let mut digest = 0xcbf2_9ce4_8422_2325_u64;
        for matrix in [None, Some(1), Some(4), Some(7), Some(9)] {
            for full_range in [false, true] {
                for (w, h) in [(64, 48), (65, 48), (64, 47), (63, 47)] {
                    let color = ColorInfo {
                        matrix,
                        full_range: Some(full_range),
                        ..ColorInfo::default()
                    };
                    let rgb = gradient(w, h, PixelFormat::YUV420P)
                        .resize_to_rgb(
                            w,
                            h,
                            Filter::Bicubic,
                            &color,
                            ChromaUpsampling::FfmpegCompatible,
                        )
                        .expect("rgb");
                    for byte in rgb.rows(0).flatten() {
                        digest = (digest ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
                    }
                }
            }
        }
        assert_eq!(digest, 0x4603_f5c8_4c55_90ee, "{digest:#018x}");
    }

    #[test]
    fn rgb_of_grey_and_colours() {
        let mut p = Picture::zeroed(8, 8, PixelFormat::YUV420P).expect("picture");
        for (plane, value) in [(0, 81u8), (1, 90), (2, 240)] {
            let (rows, _) = p.plane_rows(plane).expect("rows");
            for y in 0..rows {
                p.row_mut(plane, y).expect("row").fill(value);
            }
        }
        let rgb = p.to_rgb(&ColorInfo::default()).expect("rgb");
        assert!(rgb.rows(0).all(|r| r.chunks(3).all(|px| px == [254, 0, 0])));
        let small = p
            .resize_to_rgb(
                3,
                5,
                Filter::Bicubic,
                &ColorInfo::default(),
                ChromaUpsampling::FfmpegCompatible,
            )
            .expect("rgb");
        assert_eq!((small.width(), small.height()), (3, 5));
        assert!(
            small
                .rows(0)
                .all(|r| r.chunks(3).all(|px| px == [254, 0, 0]))
        );
        let mono = Picture::zeroed(
            4,
            4,
            PixelFormat::Yuv {
                chroma: Chroma::Mono,
                depth: 8,
            },
        )
        .expect("mono");
        let grey = mono.to_rgb(&ColorInfo::default()).expect("rgb");
        assert!(grey.rows(0).all(|r| r.iter().all(|v| *v == 0)));
    }

    /// At the source size every pixel is its own samples' colour, whatever
    /// the width, the chroma format and the padding of the rows.
    #[test]
    fn unscaled_colours_are_those_of_each_pixels_samples() {
        for chroma in [Chroma::Cs420, Chroma::Cs422, Chroma::Cs444, Chroma::Mono] {
            let format = PixelFormat::Yuv { chroma, depth: 8 };
            for (w, h) in [(1, 2), (2, 2), (5, 4), (16, 6), (33, 8)] {
                let mut seed = w * 31 + h;
                let planes = (0..format.plane_count()).map(|plane| {
                    let (width, height) = format.plane_size(plane, w, h).unwrap();
                    let stride = width as usize + 3;
                    let noise = (0..stride * height as usize).map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        (seed >> 16) as u8
                    });
                    Plane::new(noise.collect(), stride)
                });
                let picture = Picture::new(w, h, format, planes.collect()).unwrap();
                let (sx, sy) = subsampling(format);
                for (code, full) in [(1, false), (6, true), (8, false), (9, false)] {
                    let color = ColorInfo {
                        matrix: Some(code),
                        full_range: Some(full),
                        ..ColorInfo::default()
                    };
                    let (matrix, levels) = (Matrix::from_code(Some(code)), Levels::new(8, full));
                    let upsampling = ChromaUpsampling::FfmpegCompatible;
                    let rgb = picture
                        .resize_to_rgb(w, h, Filter::Bicubic, &color, upsampling)
                        .unwrap();
                    for (y, row) in rgb.rows(0).enumerate() {
                        for (x, got) in row.chunks_exact(3).enumerate() {
                            let sample = |plane: usize, x: usize, y: usize| {
                                picture.row(plane, y).map_or(128.0, |row| f64::from(row[x]))
                            };
                            let (cx, cy) = (x >> sx, y >> sy);
                            let (cb, cr) = (sample(1, cx, cy), sample(2, cx, cy));
                            let want =
                                crate::color::to_rgb8(matrix, levels, sample(0, x, y), cb, cr);
                            assert_eq!(got, want, "{format:?} {w}x{h}, {code} {full}: {x} {y}");
                        }
                    }
                }
            }
        }
    }
}
