use super::*;
impl<'a> Filter<'a> {
    fn cell(&self, x: usize, y: usize) -> Result<Cell> {
        self.cells
            .get(rows(self.cell_origin).cell_at(self.info, x, y)?)
            .copied()
            .ok_or(Error::InvalidData("intra_cell_address"))
    }

    pub(super) fn deblock_two_pass(
        &self,
        planes: &mut [&mut [u16]; 3],
        sample_origin: usize,
        component: usize,
        horizontal: bool,
        rows: Range<usize>,
        counts: &mut Counts,
    ) -> Result<()> {
        if rows.start > rows.end
            || rows.end > self.info.height as usize
            || rows.start % 8 != 0
            || rows.end % 8 != 0
        {
            return Err(Error::InvalidData("filter_row_range"));
        }
        let scale = if component == 0 { 1 } else { 2 };
        let width = self.info.width as usize / scale;
        let height = self.info.height as usize / scale;
        let origin = self::rows(sample_origin).offset(component, width)?;
        let edge_extent = if horizontal { height } else { width };
        let along_extent = if horizontal { width } else { height };
        for edge in (8..edge_extent).step_by(8) {
            if horizontal && (edge * scale <= rows.start || edge * scale > rows.end) {
                continue;
            }
            self.check_deadline()?;
            let along_range = if horizontal {
                0..along_extent
            } else {
                rows.start / scale..rows.end / scale
            };
            for along in along_range.step_by(4) {
                let [x, y] = if horizontal {
                    [along, edge]
                } else {
                    [edge, along]
                };
                let [lx, ly] = [x * scale, y * scale];
                let [px, py] = if horizontal {
                    [lx, ly - 1]
                } else {
                    [lx - 1, ly]
                };
                let qcell = self.cell(lx, ly)?;
                let pcell = self.cell(px, py)?;
                let ctu = self.filter_ctu(lx, ly)?;
                if qcell.edges() & (1 << usize::from(horizontal)) == 0
                    || ctu.deblock_disabled
                    || !self.across([lx, ly], [px, py])?
                {
                    continue;
                }
                let strength = strength(pcell, qcell, self.references, {
                    let size = 1usize << (self.info.ctb_log2 - u32::from(qcell.depth()));
                    let coordinate = if horizontal { ly } else { lx };
                    qcell.transform_edges() & (1 << usize::from(horizontal)) != 0
                        || coordinate % size == 0
                })?;
                if component == 0 {
                    *counts
                        .boundary_strengths
                        .get_mut(usize::from(strength.value()))
                        .ok_or(Error::InvalidData("filter_boundary_strength"))? += 1;
                }
                if strength == BoundaryStrength::Zero
                    || component != 0 && strength != BoundaryStrength::Two
                {
                    continue;
                }
                let qp = (i32::from(qcell.qp()) + i32::from(pcell.qp()) + 1) >> 1;
                let protected = [pcell.protected(), qcell.protected()];
                for component in component..if component == 0 { 1 } else { 3 } {
                    let plane = planes
                        .get_mut(component)
                        .ok_or(Error::InvalidData("filter_component"))?;
                    if component == 0 {
                        let samples = old_gather_edge::<8>(
                            plane,
                            [origin, width],
                            horizontal,
                            [edge, along],
                        )?;
                        let result = kernels::deblock_luma_with_strength(
                            self.depth,
                            samples,
                            qp,
                            ctu.offsets,
                            strength,
                            protected,
                        )?;
                        old_write_edge(
                            plane,
                            [origin, width, component],
                            horizontal,
                            [edge, along],
                            strength,
                            result,
                            counts,
                        )?;
                    } else {
                        let samples = old_gather_edge::<4>(
                            plane,
                            [origin, width],
                            horizontal,
                            [edge, along],
                        )?;
                        let offset = *ctu
                            .chroma_offsets
                            .get(component - 1)
                            .ok_or(Error::InvalidData("deblock_component"))?;
                        let result = kernels::deblock_chroma(
                            self.depth,
                            samples,
                            qp + offset,
                            ctu.offsets[1],
                            protected,
                        )?;
                        old_write_edge(
                            plane,
                            [origin, width, component],
                            horizontal,
                            [edge, along],
                            strength,
                            result,
                            counts,
                        )?;
                    }
                    *counts
                        .deblock_edges
                        .get_mut(component)
                        .ok_or(Error::InvalidData("filter_component"))? += 1;
                }
            }
        }
        Ok(())
    }
}
fn old_edge_line<const N: usize>(
    plane: &mut [u16],
    origin: usize,
    address: usize,
) -> Result<&mut [u16; N]> {
    address
        .checked_sub(origin)
        .and_then(|start| plane.get_mut(start..)?.first_chunk_mut::<N>())
        .ok_or(Error::InvalidData("deblock_sample"))
}

fn old_gather_edge<const N: usize>(
    plane: &mut [u16],
    [origin, width]: [usize; 2],
    horizontal: bool,
    [edge, along]: [usize; 2],
) -> Result<[[u16; N]; 4]> {
    let mut samples = [[0; N]; 4];
    if horizontal {
        for index in 0..N {
            let line = old_edge_line::<4>(plane, origin, (edge + index - N / 2) * width + along)?;
            for (row, &value) in samples.iter_mut().zip(line.iter()) {
                if let Some(sample) = row.get_mut(index) {
                    *sample = value;
                }
            }
        }
    } else {
        for (row, values) in samples.iter_mut().enumerate() {
            *values = *old_edge_line::<N>(plane, origin, (along + row) * width + edge - N / 2)?;
        }
    }
    Ok(samples)
}

fn old_write_edge<const N: usize>(
    plane: &mut [u16],
    [origin, width, component]: [usize; 3],
    horizontal: bool,
    [edge, along]: [usize; 2],
    strength: BoundaryStrength,
    result: [[u16; N]; 4],
    counts: &mut Counts,
) -> Result<()> {
    let mut changed = 0;
    let mut store = |line: &mut [u16], values: &[u16]| {
        changed += line
            .iter()
            .zip(values)
            .map(|(target, value)| u64::from(target != value))
            .sum::<u64>();
        line.copy_from_slice(values);
    };
    if horizontal {
        let mut columns = [[0; 4]; N];
        for (row, values) in result.iter().enumerate() {
            for (column, &value) in columns.iter_mut().zip(values) {
                if let Some(sample) = column.get_mut(row) {
                    *sample = value;
                }
            }
        }
        for (index, values) in columns.iter().enumerate() {
            store(
                old_edge_line::<4>(plane, origin, (edge + index - N / 2) * width + along)?,
                values,
            );
        }
    } else {
        for (row, values) in result.iter().enumerate() {
            store(
                old_edge_line::<N>(plane, origin, (along + row) * width + edge - N / 2)?,
                values,
            );
        }
    }
    *counts
        .deblock_changed_samples
        .get_mut(component)
        .ok_or(Error::InvalidData("filter_component"))? += changed;
    *counts
        .boundary_changed_samples
        .get_mut(usize::from(strength.value()))
        .and_then(|row| row.get_mut(component))
        .ok_or(Error::InvalidData("filter_component"))? += changed;
    Ok(())
}
