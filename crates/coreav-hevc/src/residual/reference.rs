use super::*;
use crate::cabac::reference::Cabac;

impl Bins for Cabac<'_, '_> {
    fn decision(&mut self, context: &mut Context) -> Result<bool> {
        Cabac::decision(self, context)
    }

    fn bypass(&mut self) -> Result<bool> {
        Cabac::bypass(self)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Coefficient {
    pub(super) significant: bool,
    pub(super) greater1: bool,
    pub(super) greater2: bool,
    pub(super) negative: bool,
}

pub(super) fn significant(mask: u16) -> [Coefficient; 16] {
    let mut coefficients = [Coefficient::default(); 16];
    for (position, coefficient) in coefficients.iter_mut().enumerate() {
        coefficient.significant = mask & (1 << position) != 0;
    }
    coefficients
}

pub(super) fn decode_block(
    bins: &mut impl Bins,
    contexts: &mut Contexts,
    block: Block,
    output: &mut [i16],
) -> Result<Decoded> {
    if !(2..=5).contains(&block.log2_size) || block.intra_mode.is_some_and(|mode| mode > 34) {
        return Err(Error::InvalidData("residual_block"));
    }
    let side = 1usize << block.log2_size;
    let output = output
        .get_mut(..side * side)
        .ok_or(Error::InvalidData("residual_output"))?;
    output.fill(0);
    let transform_skip =
        if block.transform_skip_enabled && !block.transquant_bypass && block.log2_size == 2 {
            decision(bins, &mut contexts.transform_skip, block.component.chroma())?
        } else {
            false
        };
    let x_prefix = last_prefix(bins, &mut contexts.last_x, block)?;
    let y_prefix = last_prefix(bins, &mut contexts.last_y, block)?;
    let mut last_x = last_coordinate(bins, x_prefix)?;
    let mut last_y = last_coordinate(bins, y_prefix)?;
    let scan = block.scan();
    if scan == Scan::Vertical {
        core::mem::swap(&mut last_x, &mut last_y);
    }
    let group_side = side / 4;
    let group_scan = scan.order(group_side)?;
    let coefficient_scan = scan.order(4)?;
    let last_group = group_scan.index((last_x / 4, last_y / 4))?;
    let last_position = coefficient_scan.index((last_x % 4, last_y % 4))?;
    let mut coded_groups = [false; 64];
    let mut level_state = LevelState::new(1);
    for group in (0..=last_group).rev() {
        let (gx, gy) = group_scan.coordinate(group)?;
        let neighbours = group_neighbours(&coded_groups, group_side, gx, gy)?;
        let coded = if group == last_group || group == 0 {
            true
        } else {
            decision(
                bins,
                &mut contexts.subblock,
                subblock_context(block.component, neighbours),
            )?
        };
        *coded_groups
            .get_mut(gy * group_side + gx)
            .ok_or(Error::InvalidData("residual_subblock"))? = coded;
        if !coded {
            continue;
        }
        let mut coefficients = [Coefficient::default(); 16];
        let end = if group == last_group {
            coefficients
                .get_mut(last_position)
                .ok_or(Error::InvalidData("residual_last"))?
                .significant = true;
            last_position
        } else {
            16
        };
        let mut infer_dc = group != last_group && group != 0;
        for (position, coefficient) in coefficients.iter_mut().enumerate().take(end).rev() {
            let (x, y) = coefficient_scan.coordinate(position)?;
            coefficient.significant = if position == 0 && infer_dc {
                true
            } else {
                decision(
                    bins,
                    &mut contexts.significance,
                    significance_context(block, gx * 4 + x, gy * 4 + y, neighbours)?,
                )?
            };
            if coefficient.significant {
                infer_dc = false;
            }
        }
        let levels = decode_levels(
            bins,
            contexts,
            &mut coefficients,
            block.component,
            group,
            block.sign_data_hiding_enabled && !block.transquant_bypass,
            &mut level_state,
        )?;
        for (position, level) in levels.into_iter().enumerate() {
            let (x, y) = coefficient_scan.coordinate(position)?;
            *output
                .get_mut((gy * 4 + y) * side + gx * 4 + x)
                .ok_or(Error::InvalidData("residual_output"))? = level;
        }
    }
    Ok(Decoded {
        transform_skip,
        sign_hidden_groups: level_state.hidden_groups,
    })
}

pub(super) fn decode_levels(
    bins: &mut impl Bins,
    contexts: &mut Contexts,
    coefficients: &mut [Coefficient; 16],
    component: Component,
    group: usize,
    sign_data_hiding: bool,
    state: &mut LevelState,
) -> Result<[i16; 16]> {
    let set = greater_context_set(component, group, state.greater1);
    let mut greater_context = 1;
    let mut count = 0;
    let mut first = 16;
    let mut last = 0;
    let mut first_greater1 = None;
    for (position, coefficient) in coefficients.iter_mut().enumerate().rev() {
        if !coefficient.significant {
            continue;
        }
        if count == 0 {
            last = position;
        }
        first = position;
        if count < 8 {
            coefficient.greater1 = decision(
                bins,
                &mut contexts.greater1,
                component.chroma() * 16 + set * 4 + usize::from(greater_context),
            )?;
            greater_context = advance_greater_context(greater_context, coefficient.greater1);
            if coefficient.greater1 && first_greater1.is_none() {
                first_greater1 = Some(position);
            }
        }
        count += 1;
    }
    if count == 0 {
        return Ok([0; 16]);
    }
    state.greater1 = greater_context;
    if let Some(position) = first_greater1 {
        coefficients
            .get_mut(position)
            .ok_or(Error::InvalidData("residual_greater2"))?
            .greater2 = decision(bins, &mut contexts.greater2, component.chroma() * 4 + set)?;
    }
    let hidden = sign_data_hiding && last - first > 3;
    state.hidden_groups += u64::from(hidden);
    for (position, coefficient) in coefficients.iter_mut().enumerate().rev() {
        if coefficient.significant && !(hidden && position == first) {
            coefficient.negative = bins.bypass()?;
        }
    }
    let mut levels = [0; 16];
    let mut significant_count = 0;
    let mut sum = 0;
    let mut rice = 0;
    let mut previous_abs = 0;
    for (position, (coefficient, level)) in
        coefficients.iter().zip(levels.iter_mut()).enumerate().rev()
    {
        if !coefficient.significant {
            continue;
        }
        let base = 1 + u32::from(coefficient.greater1) + u32::from(coefficient.greater2);
        let threshold = if significant_count < 8 {
            if Some(position) == first_greater1 {
                3
            } else {
                2
            }
        } else {
            1
        };
        let remaining = if base == threshold {
            rice = next_rice(rice, previous_abs);
            let value = remaining_level(bins, rice)?;
            previous_abs = base + value;
            value
        } else {
            0
        };
        let magnitude = base + remaining;
        if magnitude > 32768 {
            return Err(Error::InvalidData("coefficient_level"));
        }
        sum += magnitude;
        let negative = coefficient.negative || (hidden && position == first && sum & 1 != 0);
        *level = signed_level(magnitude, negative)?;
        significant_count += 1;
    }
    Ok(levels)
}
