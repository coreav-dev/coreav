#![forbid(unsafe_code)]

use crate::vlc::{CHROMA_ZEROS, RUNS, TOKENS, ZEROS};
use crate::{
    Error, Result,
    bits::{Bits, Sink},
    transform as t,
};

#[derive(Clone, Copy)]
pub(crate) enum Block<'a> {
    Raster { levels: &'a [i32; 16], skip: usize },
    ChromaDc(&'a [i32; 4]),
}

impl Block<'_> {
    #[inline]
    pub(crate) fn is_zero(self) -> bool {
        match self {
            Self::Raster { levels, skip } => {
                let [dc, ac @ ..] = levels;
                let dc = if skip == 0 { *dc } else { 0 };
                ac.iter().fold(dc, |any, &level| any | level) == 0
            }
            Self::ChromaDc(dc) => dc.iter().all(|&level| level == 0),
        }
    }

    fn scan(self) -> Result<([i32; 16], usize, usize)> {
        Ok(match self {
            Self::Raster { levels, skip } => (t::scan(levels)?, skip, 16),
            Self::ChromaDc(dc) => {
                let mut values = [0; 16];
                for (value, &level) in values.iter_mut().zip(dc) {
                    *value = level;
                }
                (values, 0, 4)
            }
        })
    }
}

fn column(nc: i32) -> Result<usize> {
    match nc {
        -1 => Ok(4),
        0..=1 => Ok(0),
        2..=3 => Ok(1),
        4..=7 => Ok(2),
        8.. => Ok(3),
        _ => Err(Error::Internal),
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Cost {
    fixed: u16,
    token: u8,
    pub(crate) total: u8,
}

fn width(code: Option<&u32>) -> Result<usize> {
    match code.map(|code| code & 31) {
        Some(0) => Err(Error::Syntax),
        Some(width) => Ok(width as usize),
        None => Err(Error::Internal),
    }
}

impl Cost {
    #[inline]
    pub(crate) fn new(block: Block<'_>) -> Result<Self> {
        if block.is_zero() {
            return Ok(Self::default());
        }
        match block {
            Block::Raster { levels, skip } => Self::scanned(&t::scan(levels)?, skip),
            Block::ChromaDc(dc) => Self::scanned(dc, 0),
        }
    }

    #[inline(never)]
    fn scanned<const N: usize>(scan: &[i32; N], skip: usize) -> Result<Self> {
        let mut mask = 0u32;
        for (position, &level) in scan.iter().enumerate() {
            mask |= u32::from(level != 0) << position;
        }
        mask >>= skip;
        if mask == 0 {
            return Ok(Self::default());
        }
        let coefficients = scan.get(skip..).ok_or(Error::Internal)?;
        let size = coefficients.len();
        let total = mask.count_ones() as usize;
        let last = (31 - mask.leading_zeros()) as usize;
        let zeros = last + 1 - total;
        let top = |rest: u32| (31 - rest.leading_zeros()) as usize;
        let mut rest = mask;
        let mut trailing = 0;
        while trailing < 3 && rest != 0 {
            let position = top(rest);
            if coefficients
                .get(position)
                .ok_or(Error::Internal)?
                .unsigned_abs()
                != 1
            {
                break;
            }
            rest ^= 1 << position;
            trailing += 1;
        }
        let mut fixed = trailing;
        let mut suffix = u32::from(total > 10 && trailing < 3);
        let mut first = trailing < 3;
        while rest != 0 {
            let position = top(rest);
            rest ^= 1 << position;
            let level = *coefficients.get(position).ok_or(Error::Internal)?;
            let abs = u64::from(level.unsigned_abs());
            let mut code = abs * 2 - 2 + u64::from(level < 0);
            if first {
                code = code.checked_sub(2).ok_or(Error::Syntax)?;
                first = false;
            }
            fixed += level_width(code, suffix)?;
            suffix = suffix.max(1);
            if abs > *GROW.get(suffix as usize).ok_or(Error::Internal)? {
                suffix += 1;
            }
        }
        let mut rest = mask ^ (1 << last);
        let mut previous = last;
        let mut left = zeros;
        while left > 0 && rest != 0 {
            let position = top(rest);
            rest ^= 1 << position;
            let run = previous - position - 1;
            fixed += width(RUNS.get(left.min(7) - 1).and_then(|r| r.get(run)))?;
            left -= run;
            previous = position;
        }
        if total < size {
            let table = if size == 4 {
                &CHROMA_ZEROS[..]
            } else {
                &ZEROS[..]
            };
            fixed += width(table.get(total - 1).and_then(|r| r.get(zeros)))?;
        }
        Ok(Self {
            fixed: u16::try_from(fixed).map_err(|_| Error::Internal)?,
            token: (total * 4 + trailing) as u8,
            total: total as u8,
        })
    }

    pub(crate) fn bits(self, nc: i32) -> Result<usize> {
        let width = TOKENS
            .get(usize::from(self.token))
            .and_then(|tokens| tokens.get(column(nc).ok()?))
            .ok_or(Error::Internal)?
            & 31;
        if width == 0 {
            return Err(Error::Syntax);
        }
        Ok(usize::from(self.fixed) + width as usize)
    }
}

pub(crate) fn residual(w: &mut Bits, block: Block<'_>, nc: i32) -> Result<u8> {
    let (scan, skip, end) = block.scan()?;
    let coefficients = scan.get(skip..end).ok_or(Error::Internal)?;
    let mut values = [0i32; 16];
    let mut positions = [0usize; 16];
    let mut total = 0;
    for (position, &level) in coefficients.iter().enumerate() {
        if level != 0 {
            *values.get_mut(total).ok_or(Error::Internal)? = level;
            *positions.get_mut(total).ok_or(Error::Internal)? = position;
            total += 1;
        }
    }
    let values = values.get(..total).ok_or(Error::Internal)?;
    let mut trailing = 0;
    for &level in values.iter().rev().take(3) {
        if level.unsigned_abs() != 1 {
            break;
        }
        trailing += 1;
    }
    let column = column(nc)?;
    let token = TOKENS
        .get(total * 4 + trailing)
        .and_then(|row| row.get(column))
        .ok_or(Error::Internal)?;
    w.code(*token)?;
    let mut signs = 0;
    for &level in values.iter().rev().take(trailing) {
        signs = (signs << 1) | u64::from(level < 0);
    }
    w.u(trailing as u32, signs)?;
    let mut suffix = u32::from(total > 10 && trailing < 3);
    for (i, &level) in values.iter().rev().enumerate().skip(trailing) {
        let abs = u64::from(level.unsigned_abs());
        let mut code = abs * 2 - 2 + u64::from(level < 0);
        if i == trailing && trailing < 3 {
            code = code.checked_sub(2).ok_or(Error::Syntax)?;
        }
        let (width, value) = level_code(code, suffix)?;
        w.u(width, value)?;
        suffix = suffix.max(1);
        if suffix < 6 && abs > 3u64 << (suffix - 1) {
            suffix += 1;
        }
    }
    if total != 0 && total < coefficients.len() {
        let zeros = positions.get(total - 1).ok_or(Error::Internal)? + 1 - total;
        let table = if coefficients.len() == 4 {
            &CHROMA_ZEROS[..]
        } else {
            &ZEROS[..]
        };
        w.code(
            *table
                .get(total - 1)
                .and_then(|r| r.get(zeros))
                .ok_or(Error::Internal)?,
        )?;
    }
    if total > 1 {
        let mut left = positions.get(total - 1).ok_or(Error::Internal)? + 1 - total;
        for i in (1..total).rev() {
            if left == 0 {
                break;
            }
            let run = positions.get(i).ok_or(Error::Internal)?
                - positions.get(i - 1).ok_or(Error::Internal)?
                - 1;
            w.code(
                *RUNS
                    .get(left.min(7) - 1)
                    .and_then(|r| r.get(run))
                    .ok_or(Error::Internal)?,
            )?;
            left -= run;
        }
    }
    Ok(total as u8)
}

const GROW: [u64; 7] = [0, 3, 6, 12, 24, 48, u64::MAX];

#[inline]
fn level_width(code: u64, suffix: u32) -> Result<usize> {
    let (width, escape) = if suffix == 0 {
        if code < 14 {
            return Ok(code as usize + 1);
        }
        if code < 30 {
            return Ok(19);
        }
        (28, code - 30)
    } else {
        let prefix = code >> suffix;
        if prefix < 15 {
            return Ok((prefix + 1) as usize + suffix as usize);
        }
        (28, code - (15 << suffix))
    };
    if escape < 4096 {
        Ok(width)
    } else {
        Err(Error::Coefficient)
    }
}

fn level_code(code: u64, suffix: u32) -> Result<(u32, u64)> {
    let (prefix, size, base) = if suffix == 0 {
        if code < 14 {
            (code as u32, 0, code)
        } else if code < 30 {
            (14, 4, 14)
        } else {
            (15, 12, 30)
        }
    } else {
        let prefix = (code >> suffix).min(15) as u32;
        (
            prefix,
            if prefix == 15 { 12 } else { suffix },
            u64::from(prefix) << suffix,
        )
    };
    let remainder = code - base;
    if remainder >= 1 << size {
        return Err(Error::Coefficient);
    }
    Ok((prefix + 1 + size, (1 << size) | remainder))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod cost_tests {
    use super::*;

    fn block<'a>(values: &'a [i32; 16], dc: &'a [i32; 4], size: usize) -> Block<'a> {
        match size {
            4 => Block::ChromaDc(dc),
            15 => Block::Raster {
                levels: values,
                skip: 1,
            },
            _ => Block::Raster {
                levels: values,
                skip: 0,
            },
        }
    }

    #[test]
    fn direct_level_codes_match_every_prefix_and_escape_boundary() {
        for suffix in 0..=6 {
            for code in (0..8192).chain([u32::MAX as u64, u64::MAX >> 1]) {
                let expected = (0..=15u32).find_map(|prefix| {
                    let size = if prefix == 14 && suffix == 0 {
                        4
                    } else if prefix == 15 {
                        12
                    } else {
                        suffix
                    };
                    let base = (u64::from(prefix) << suffix)
                        + if prefix == 15 && suffix == 0 { 15 } else { 0 };
                    (code >= base && code - base < 1u64 << size)
                        .then(|| (prefix + 1 + size, (1 << size) | (code - base)))
                });
                assert_eq!(level_code(code, suffix).ok(), expected, "{code}/{suffix}");
                assert_eq!(
                    level_width(code, suffix).ok(),
                    expected.map(|(width, _)| width as usize),
                    "{code}/{suffix}"
                );
            }
        }
    }

    #[test]
    fn cached_cost_matches_the_writer_for_every_context_and_residual_shape() {
        let mut state = 1u32;
        for size in [4, 15, 16] {
            for _ in 0..1024 {
                let mut values = [0; 16];
                for value in values.iter_mut().take(size) {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    *value = match state % 5 {
                        0 => (state % 63) as i32 - 31,
                        1 => 1,
                        2 => -1,
                        _ => 0,
                    };
                }
                let dc = [values[0], values[1], values[2], values[3]];
                let block = block(&values, &dc, size);
                let first = if size == 4 { -1 } else { 0 };
                let cached = Cost::new(block).unwrap();
                for nc in first..=16 {
                    let mut writer = Bits::new(usize::MAX);
                    assert_eq!(residual(&mut writer, block, nc).unwrap(), cached.total);
                    assert_eq!(writer.len, cached.bits(nc).unwrap());
                }
            }
        }
        assert!(
            Cost::new(Block::Raster {
                levels: &[i32::MAX; 16],
                skip: 0
            })
            .is_err()
        );
    }

    #[test]
    fn table_rate_matches_the_writer_through_escapes_and_refusals() {
        let mut state = 7u64;
        let mut refusals = 0;
        for size in [4, 15, 16] {
            for _ in 0..20_000 {
                let mut values = [0; 16];
                for value in values.iter_mut().take(size) {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let r = (state >> 33) as u32;
                    let magnitude = match r % 11 {
                        0..=4 => 0,
                        5 | 6 => 1,
                        7 => r >> 8 & 15,
                        8 => r >> 8 & 255,
                        9 => r >> 8 & 4095,
                        _ => [2063, 2064, 4110, 1 << 16, i32::MAX as u32][(r >> 8) as usize % 5],
                    } as i32;
                    *value = if r & 128 == 0 { magnitude } else { -magnitude };
                }
                if state % 97 == 0 {
                    values[(state >> 40) as usize % size] = i32::MIN;
                }
                let dc = [values[0], values[1], values[2], values[3]];
                let block = block(&values, &dc, size);
                let first = if size == 4 { -1 } else { 0 };
                for nc in first..=16 {
                    let mut writer = Bits::new(usize::MAX);
                    let written = residual(&mut writer, block, nc).map(|total| (writer.len, total));
                    let table = Cost::new(block).and_then(|cost| Ok((cost.bits(nc)?, cost.total)));
                    assert_eq!(table, written, "{values:?} {nc}");
                    refusals += usize::from(written.is_err());
                }
            }
        }
        assert!(refusals > 1000);
    }

    #[test]
    fn every_reachable_zero_and_run_code_has_a_length() {
        let coded = |codes: &[u32]| codes.iter().all(|code| code & 31 != 0);
        for (total, row) in (1..).zip(&ZEROS) {
            assert!(coded(&row[..=16 - total]), "{total}");
        }
        for (total, row) in (1..).zip(&CHROMA_ZEROS) {
            assert!(coded(&row[..=4 - total]), "{total}");
        }
        for left in 1..=14 {
            assert!(coded(&RUNS[left.min(7) - 1][..=left]), "{left}");
        }
    }
}
