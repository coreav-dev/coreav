//! The in-loop filters as the specification orders them, each run on the
//! whole frame into a frame of its own: what filtering by rows, in place,
//! must give. It shares the kernels and the choice of what each block uses
//! with it, and none of the rows it keeps.

use super::*;

impl Frame<'_> {
    /// `LrFrame` of the reconstructed samples `curr`.
    pub(super) fn whole<P: Pixel>(&self, mut curr: Planes<P>) -> Result<Planes<P>> {
        let level = self.hdr.loop_filter.level;
        let (mi_rows, mi_cols) = self.blocks.mi_dims();
        if self.deblocks() {
            for plane in 0..self.num_planes {
                if plane == 0 || at(&level, 1 + plane) != 0 {
                    let mut view = curr.plane_mut(plane).ok_or(FILTER_ERROR)?;
                    for pass in [Pass::Vertical, Pass::Horizontal] {
                        self.loop_filter_plane(&mut view, plane, pass, 0..mi_rows)?;
                    }
                }
            }
        }
        let mut cdef = curr.try_clone()?;
        let mut source = Band::new(&curr, 0)?;
        for plane in 0..self.num_planes {
            let rows = (mi_rows * MI_SIZE) >> self.subsampling(plane).1;
            source.push(plane, curr.rows(plane, 0..rows))?;
        }
        for r in (0..mi_rows).step_by(2) {
            for c in (0..mi_cols).step_by(2) {
                let blocks = self.blocks.tile_at(r, c).ok_or(FILTER_ERROR)?;
                if let Ok(idx) = usize::try_from(blocks.cdef_idx(r, c)) {
                    self.cdef_block(&source, &mut cdef, blocks, r, c, idx)?;
                }
            }
        }
        if self.hdr.size.use_superres {
            curr = self.upscale_whole(&curr)?;
            cdef = self.upscale_whole(&cdef)?;
        }
        let mut lr = cdef.try_clone()?;
        for plane in 0..self.num_planes {
            if at(&self.hdr.loop_restoration.types, plane) != RestorationType::None {
                self.restore_plane(&curr, &cdef, &mut lr, plane)?;
            }
        }
        Ok(lr)
    }

    /// The upscaling process (7.16): the frame `UpscaledWidth` wide.
    fn upscale_whole<P: Pixel>(&self, frame: &Planes<P>) -> Result<Planes<P>> {
        let size = &self.hdr.size;
        let aligned = (size.upscaled_width as usize).next_multiple_of(64);
        let rows = frame.sizes().map(|s| s.1);
        let mut sizes = [(aligned, at(&rows, 0)), (0, 0), (0, 0)];
        for plane in 1..self.num_planes {
            if let Some(s) = sizes.get_mut(plane) {
                *s = (aligned >> self.sub_x, at(&rows, plane));
            }
        }
        let mut out = Planes::new(sizes)?;
        let (_, mi_cols) = self.blocks.mi_dims();
        for plane in 0..self.num_planes {
            let (sub_x, sub_y) = self.subsampling(plane);
            let up = Upscale {
                downscaled_w: round2(size.frame_width, sub_x),
                upscaled_w: round2(size.upscaled_width, sub_x),
                h: round2(size.frame_height, sub_y),
                src_w: (mi_cols >> sub_x) * MI_SIZE,
            };
            let src = frame.plane(plane, up.src_w, up.h).ok_or(FILTER_ERROR)?;
            let mut dst = out.plane_mut(plane).ok_or(FILTER_ERROR)?;
            superres_upscale(src, &mut dst, up, self.bit_depth).ok_or(FILTER_ERROR)?;
        }
        Ok(out)
    }

    /// The loop restoration process (7.17) of `plane`, from `curr`
    /// (`UpscaledCurrFrame`) and `cdef` (`UpscaledCdefFrame`) to `lr`
    /// (`LrFrame`): the loop restore block process (7.17.1) of every 4x4
    /// block, run on the blocks of one 4x4 row that share a unit at once.
    fn restore_plane<P: Pixel>(
        &self,
        curr: &Planes<P>,
        cdef: &Planes<P>,
        lr: &mut Planes<P>,
        plane: usize,
    ) -> Result<()> {
        let size = &self.hdr.size;
        let (sub_x, sub_y) = self.subsampling(plane);
        let unit_size = usize::from(at(&self.hdr.loop_restoration.sizes, plane)).max(1);
        let (unit_rows, unit_cols) = restoration_units(self.hdr, plane, (sub_x, sub_y));
        let units = self.blocks.lr_units(plane, unit_rows, unit_cols)?;
        let plane_end_x = round2(size.upscaled_width, sub_x).saturating_sub(1);
        let plane_end_y = round2(size.frame_height, sub_y).saturating_sub(1);
        let (w, h) = (plane_end_x + 1, plane_end_y + 1);
        let curr_view = curr.plane(plane, w, h).ok_or(FILTER_ERROR)?;
        let cdef_view = cdef.plane(plane, w, h).ok_or(FILTER_ERROR)?;
        let mut dst = lr.plane_mut(plane).ok_or(FILTER_ERROR)?;
        for row in 0..(size.frame_height as usize).div_ceil(MI_SIZE) {
            let luma_y = row * MI_SIZE;
            let y = luma_y >> sub_y;
            if y > plane_end_y {
                continue;
            }
            let stripe_num = (luma_y + 8) / 64;
            let stripe_start_y = (stripe_num as isize * 64 - 8) >> sub_y;
            let source = Source {
                curr: curr_view,
                cdef: cdef_view,
                plane_end_x,
                plane_end_y,
                stripe_start_y,
                stripe_end_y: stripe_start_y + (64 >> sub_y) - 1,
            };
            let unit_row = (unit_rows - 1).min(((luma_y + 8) >> sub_y) / unit_size);
            let h = (MI_SIZE >> sub_y).min(plane_end_y - y + 1);
            for unit_col in 0..unit_cols {
                let start = unit_col * unit_size;
                let end = if unit_col + 1 == unit_cols {
                    plane_end_x + 1
                } else {
                    (start + unit_size).min(plane_end_x + 1)
                };
                let unit = at(&units, unit_row * unit_cols + unit_col);
                let mut x = start;
                while x < end {
                    let block = RestorationBlock {
                        x,
                        y,
                        w: (end - x).min(64),
                        h,
                    };
                    let done = match usize::from(unit.lr_type) {
                        RESTORE_WIENER => wiener_filter(
                            &source,
                            &mut dst,
                            block,
                            unit.wiener.map(|p| p.map(i32::from)),
                            self.bit_depth,
                        ),
                        RESTORE_SGRPROJ => self_guided_filter(
                            &source,
                            &mut dst,
                            block,
                            SGR_PARAMS
                                .get(usize::from(unit.sgr_set))
                                .copied()
                                .unwrap_or_default(),
                            unit.sgr_xqd.map(i32::from),
                            self.bit_depth,
                        ),
                        _ => Some(()),
                    };
                    done.ok_or(FILTER_ERROR)?;
                    x += block.w;
                }
            }
        }
        Ok(())
    }
}
