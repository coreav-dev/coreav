//! The in-loop filters as the specification orders them, each run on the
//! whole frame into a frame of its own: what filtering by rows, in place,
//! must give. It decides at every 4x4 position alone whether the loop
//! filter filters its edge, and runs CDEF also where its strengths are 0. It
//! shares the kernels, the loop filter's strength and loop restoration's
//! choice of what each block uses with filtering by rows, and none of the
//! rows that keeps.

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
                        let (sub_x, sub_y) = self.subsampling(plane);
                        for row in (0..mi_rows).step_by(1 << sub_y) {
                            for col in (0..mi_cols).step_by(1 << sub_x) {
                                self.edge_at(&mut view, plane, pass, row, col)?;
                            }
                        }
                    }
                }
            }
        }
        let mut cdef = curr.clone();
        let mut source = Band::new(&curr, 0)?;
        for plane in 0..self.num_planes {
            let rows = (mi_rows * MI_SIZE) >> self.subsampling(plane).1;
            source.push(plane, curr.rows(plane, 0..rows))?;
        }
        for r in (0..mi_rows).step_by(2) {
            for c in (0..mi_cols).step_by(2) {
                let blocks = self.blocks.tile_at(r, c).ok_or(FILTER_ERROR)?;
                if let Ok(idx) = usize::try_from(blocks.cdef_idx(r, c)) {
                    self.cdef_whole_block(&source, &mut cdef, blocks, r, c, idx)?;
                }
            }
        }
        if self.hdr.size.use_superres {
            curr = self.upscale_whole(&curr)?;
            cdef = self.upscale_whole(&cdef)?;
        }
        let mut lr = cdef.clone();
        for plane in 0..self.num_planes {
            if at(&self.hdr.loop_restoration.types, plane) != RestorationType::None {
                self.restore_plane(&curr, &cdef, &mut lr, plane)?;
            }
        }
        Ok(lr)
    }

    /// The CDEF block process (7.15.1), which finds the direction of every
    /// block and filters every plane, whatever the strengths.
    fn cdef_whole_block<P: Pixel>(
        &self,
        source: &Band<P>,
        cdef: &mut Planes<P>,
        blocks: &TileBlocks,
        r: usize,
        c: usize,
        idx: usize,
    ) -> Result<()> {
        if (0..4).all(|k| blocks.mi(r + k / 2, c + k % 2).skip) {
            return Ok(());
        }
        let params = &self.hdr.cdef;
        let coeff_shift = i64::from(self.bit_depth.bits() - 8);
        let luma = self.cdef_source(source, 0)?;
        let (y_dir, var) =
            cdef_direction(luma, c * MI_SIZE, r * MI_SIZE, self.bit_depth).ok_or(FILTER_ERROR)?;
        for plane in 0..self.num_planes {
            let (sub_x, sub_y) = self.subsampling(plane);
            let (pri, sec) = if plane == 0 {
                (&params.y_pri_strength, &params.y_sec_strength)
            } else {
                (&params.uv_pri_strength, &params.uv_sec_strength)
            };
            let mut pri = i64::from(at(pri, idx)) << coeff_shift;
            let sec = i64::from(at(sec, idx)) << coeff_shift;
            let dir = match (pri, plane) {
                (0, _) => 0,
                (_, 0) => y_dir,
                _ => usize::from(CDEF_UV_DIR[sub_x][sub_y][y_dir]),
            };
            if plane == 0 {
                let var_str = (var >> 6).checked_ilog2().map_or(0, |log2| log2.min(12));
                pri = match var {
                    0 => 0,
                    _ => (pri * (4 + i64::from(var_str)) + 8) >> 4,
                };
            }
            let damping = i64::from(params.damping) + coeff_shift - i64::from(plane > 0);
            let strength = CdefStrength {
                pri,
                sec,
                damping,
                dir,
            };
            cdef_filter(
                self.cdef_source(source, plane)?,
                &mut cdef.plane_mut(plane).ok_or(FILTER_ERROR)?,
                (c * MI_SIZE) >> sub_x,
                (r * MI_SIZE) >> sub_y,
                (r * MI_SIZE) >> sub_y,
                8 >> sub_x,
                8 >> sub_y,
                strength,
                self.bit_depth,
            )
            .ok_or(FILTER_ERROR)?;
        }
        Ok(())
    }

    /// The edge loop filter process (7.14.2) at one position.
    fn edge_at<P: Pixel>(
        &self,
        view: &mut PlaneMut<'_, P>,
        plane: usize,
        pass: Pass,
        row: usize,
        col: usize,
    ) -> Result<()> {
        let (sub_x, sub_y) = self.subsampling(plane);
        let vertical = pass == Pass::Vertical;
        let (x, y) = (col * MI_SIZE, row * MI_SIZE);
        let (row, col) = (row | sub_y, col | sub_x);
        let on_screen = x < self.hdr.size.frame_width as usize
            && y < self.hdr.size.frame_height as usize
            && if vertical { x != 0 } else { y != 0 };
        if !on_screen {
            return Ok(());
        }
        let (x_p, y_p) = (x >> sub_x, y >> sub_y);
        let (prev_row, prev_col) = if vertical {
            (row, col - (1 << sub_x))
        } else {
            (row - (1 << sub_y), col)
        };
        let blocks = self.blocks.tile_at(row, col).ok_or(FILTER_ERROR)?;
        let prev = self
            .blocks
            .tile_at(prev_row, prev_col)
            .ok_or(FILTER_ERROR)?;
        let mi = blocks.mi(row, col);
        let plane_size = usize::from(SUBSAMPLED_SIZE[usize::from(mi.mi_size)][sub_x][sub_y]);
        let (at_edge, tx_sides, block_sides) = if vertical {
            (x_p, &TX_WIDTH, &NUM_4X4_BLOCKS_WIDE)
        } else {
            (y_p, &TX_HEIGHT, &NUM_4X4_BLOCKS_HIGH)
        };
        let tx_side = usize::from(tx_sides[blocks.lf_tx_size(plane, row, col)]);
        let prev_tx_side = usize::from(tx_sides[prev.lf_tx_size(plane, prev_row, prev_col)]);
        let is_block_edge = at_edge % (usize::from(block_sides[plane_size]) * MI_SIZE) == 0;
        let is_intra = mi.ref_frame[0] <= INTRA_FRAME as i8;
        if at_edge % tx_side != 0 || !(is_block_edge || !mi.skip || is_intra) {
            return Ok(());
        }
        let most = if plane == 0 { 16 } else { 8 };
        let filter_size = match tx_side.min(prev_tx_side).min(most) {
            16 => FilterSize::Sixteen,
            8 => FilterSize::Eight,
            _ => FilterSize::Four,
        };
        let mut strength = self.strength(blocks, (row, col), plane, pass);
        if strength.0 == 0 {
            strength = self.strength(prev, (prev_row, prev_col), plane, pass);
        }
        let (lvl, strength) = strength;
        if lvl > 0 {
            loop_filter_edge(
                view,
                x_p,
                y_p,
                pass,
                MI_SIZE,
                filter_size,
                plane > 0,
                strength,
                self.bit_depth,
            )
            .ok_or(FILTER_ERROR)?;
        }
        Ok(())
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
                        to_y: y,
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
