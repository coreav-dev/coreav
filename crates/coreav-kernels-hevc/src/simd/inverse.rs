use super::Avx2;
use crate::inverse::{DCT_4, DCT_8, DCT_16, DCT_32, DST_4, Quantizer};
use crate::{Block, BlockMut, Error};
use core::arch::x86_64::*;

type Pairs = [[i16; 64]; 16];
type Butterfly = [[[i32; 8]; 16]; 2];

#[expect(clippy::indexing_slicing, reason = "compile-time table construction")]
const fn pairs<const N: usize>(matrix: &[[i32; N]; N]) -> Pairs {
    let mut table = [[0; 64]; 16];
    let mut pair = 0;
    while pair < N / 2 {
        let mut position = 0;
        while position < N {
            table[pair][2 * position] = matrix[2 * pair][position] as i16;
            table[pair][2 * position + 1] = matrix[2 * pair + 1][position] as i16;
            position += 1;
        }
        pair += 1;
    }
    table
}

const fn pack(low: i32, high: i32) -> i32 {
    ((low as u32 & 0xffff) | ((high as u32 & 0xffff) << 16)) as i32
}

#[expect(clippy::indexing_slicing, reason = "compile-time table construction")]
const fn butterfly<const N: usize>(matrix: &[[i32; N]; N]) -> Butterfly {
    let mut table = [[[0; 8]; 16]; 2];
    let mut parity = 0;
    while parity < 2 {
        let mut position = 0;
        while position < N / 2 {
            let mut pair = 0;
            while 4 * pair + parity + 2 < N {
                let frequency = 4 * pair + parity;
                table[parity][position][pair] =
                    pack(matrix[frequency][position], matrix[frequency + 2][position]);
                pair += 1;
            }
            position += 1;
        }
        parity += 1;
    }
    table
}

static PAIRS_DST_4: Pairs = pairs(&DST_4);
static PAIRS_DCT_4: Pairs = pairs(&DCT_4);
static PAIRS_DCT_8: Pairs = pairs(&DCT_8);
static PAIRS_DCT_16: Pairs = pairs(&DCT_16);
static PAIRS_DCT_32: Pairs = pairs(&DCT_32);
static BUTTERFLY_DCT_8: Butterfly = butterfly(&DCT_8);
static BUTTERFLY_DCT_16: Butterfly = butterfly(&DCT_16);
static BUTTERFLY_DCT_32: Butterfly = butterfly(&DCT_32);

impl Avx2 {
    pub(crate) fn inverse_4(
        self,
        dst: bool,
        quantizer: Quantizer,
        coefficients: Block<'_, i16>,
        scaling: &[u8],
        output: BlockMut<'_, i32>,
    ) -> Result<(), Error> {
        if coefficients.size.side() != 4 || output.size.side() != 4 {
            return Err(Error::BlockSize);
        }
        let factors = scaling.first_chunk::<16>().ok_or(Error::Buffer)?;
        let table = if dst { &PAIRS_DST_4 } else { &PAIRS_DCT_4 };
        unsafe { transform_4(quantizer, coefficients, factors, table, output) };
        Ok(())
    }

    pub(crate) fn inverse<const N: usize>(
        self,
        quantizer: Quantizer,
        coefficients: Block<'_, i16>,
        scaling: &[u8],
        output: BlockMut<'_, i32>,
    ) -> Result<(), Error> {
        let (pairs, butterfly) = match N {
            8 => (&PAIRS_DCT_8, &BUTTERFLY_DCT_8),
            16 => (&PAIRS_DCT_16, &BUTTERFLY_DCT_16),
            32 => (&PAIRS_DCT_32, &BUTTERFLY_DCT_32),
            _ => return Err(Error::BlockSize),
        };
        if coefficients.size.side() != N || output.size.side() != N || scaling.len() < N * N {
            return Err(Error::BlockSize);
        }
        let mut scaled = [[0; N]; N];
        let mut intermediate = [[0; N]; N];
        let (rows, columns) = unsafe { dequantize(quantizer, coefficients, scaling, &mut scaled) };
        unsafe {
            vertical(&scaled, rows, columns, butterfly, &mut intermediate);
            horizontal(&intermediate, columns, pairs, quantizer.shift, output);
        }
        Ok(())
    }

    pub(crate) fn reconstruct_4(
        self,
        dst: bool,
        quantizer: Quantizer,
        coefficients: Block<'_, i16>,
        scaling: &[u8],
        samples: BlockMut<'_, u16>,
        max: u16,
    ) -> Result<(), Error> {
        if coefficients.size.side() != 4 || samples.size.side() != 4 {
            return Err(Error::BlockSize);
        }
        let factors = scaling.first_chunk::<16>().ok_or(Error::Buffer)?;
        let table = if dst { &PAIRS_DST_4 } else { &PAIRS_DCT_4 };
        if unsafe { out_of_range(&samples, max) } {
            return Err(Error::Sample);
        }
        unsafe {
            let rows = transform_rows_4(quantizer, coefficients, factors, table);
            add_rows_4(rows, samples, max);
        }
        Ok(())
    }

    pub(crate) fn reconstruct<const N: usize>(
        self,
        quantizer: Quantizer,
        coefficients: Block<'_, i16>,
        scaling: &[u8],
        samples: BlockMut<'_, u16>,
        max: u16,
    ) -> Result<(), Error> {
        let (pairs, butterfly) = match N {
            8 => (&PAIRS_DCT_8, &BUTTERFLY_DCT_8),
            16 => (&PAIRS_DCT_16, &BUTTERFLY_DCT_16),
            32 => (&PAIRS_DCT_32, &BUTTERFLY_DCT_32),
            _ => return Err(Error::BlockSize),
        };
        if coefficients.size.side() != N || samples.size.side() != N || scaling.len() < N * N {
            return Err(Error::BlockSize);
        }
        if unsafe { out_of_range(&samples, max) } {
            return Err(Error::Sample);
        }
        let mut scaled = [[0; N]; N];
        let (rows, columns) = unsafe { dequantize(quantizer, coefficients, scaling, &mut scaled) };
        if rows == 0 {
            return Ok(());
        }
        if (rows, columns) == (1, 1) {
            let dc = scaled.first().and_then(|row| row.first()).copied();
            let first = (64 * i32::from(dc.unwrap_or(0)) + 64) >> 7;
            let value = (64 * first + (1 << (quantizer.shift - 1))) >> quantizer.shift;
            unsafe { add_constant::<N>(value, samples, max) };
            return Ok(());
        }
        let mut intermediate = [[0; N]; N];
        unsafe {
            vertical(&scaled, rows, columns, butterfly, &mut intermediate);
            horizontal_add(&intermediate, columns, pairs, quantizer.shift, samples, max);
        }
        Ok(())
    }

    pub(crate) fn add_residual(
        self,
        prediction: Block<'_, u16>,
        residual: Block<'_, i32>,
        output: BlockMut<'_, u16>,
        max: u16,
    ) -> Result<(), Error> {
        let n = prediction.size.side();
        if residual.size.side() != n || output.size.side() != n {
            return Err(Error::BlockSize);
        }
        if exceeds(prediction, max)? {
            return Err(Error::Sample);
        }
        unsafe { add(Some(prediction), residual, output, max) };
        Ok(())
    }

    pub(crate) fn add_residual_in_place(
        self,
        residual: Block<'_, i32>,
        samples: BlockMut<'_, u16>,
        max: u16,
    ) -> Result<(), Error> {
        if residual.size.side() != samples.size.side() {
            return Err(Error::BlockSize);
        }
        let current = Block {
            data: &*samples.data,
            stride: samples.stride,
            size: samples.size,
        };
        if exceeds(current, max)? {
            return Err(Error::Sample);
        }
        unsafe { add(None, residual, samples, max) };
        Ok(())
    }
}

fn exceeds(block: Block<'_, u16>, max: u16) -> Result<bool, Error> {
    let n = block.size.side();
    for y in 0..n {
        let row = block
            .data
            .get(y * block.stride..y * block.stride + n)
            .ok_or(Error::Buffer)?;
        if crate::domain::exceeds(row, max) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[inline]
#[target_feature(enable = "avx2")]
fn dequantize_8(quantizer: Quantizer, levels: __m128i, factors: __m128i) -> __m128i {
    let scale = _mm256_mullo_epi32(
        _mm256_cvtepu8_epi32(factors),
        _mm256_set1_epi32(quantizer.level_scale),
    );
    let product = _mm256_mullo_epi32(_mm256_cvtepi16_epi32(levels), scale);
    let scaled = if quantizer.left >= quantizer.right {
        let clamped = _mm256_min_epi32(
            _mm256_max_epi32(product, _mm256_set1_epi32(-32768)),
            _mm256_set1_epi32(32767),
        );
        _mm256_sll_epi32(
            clamped,
            _mm_cvtsi32_si128((quantizer.left - quantizer.right) as i32),
        )
    } else {
        let distance = quantizer.right - quantizer.left;
        _mm256_sra_epi32(
            _mm256_add_epi32(product, _mm256_set1_epi32(1 << (distance - 1))),
            _mm_cvtsi32_si128(distance as i32),
        )
    };
    let packed = _mm256_packs_epi32(scaled, scaled);
    _mm256_castsi256_si128(_mm256_permute4x64_epi64::<0b1000>(packed))
}

#[target_feature(enable = "avx2")]
unsafe fn dequantize<const N: usize>(
    quantizer: Quantizer,
    coefficients: Block<'_, i16>,
    scaling: &[u8],
    scaled: &mut [[i16; N]; N],
) -> (usize, usize) {
    let mut rows = 0;
    let mut any = [_mm_setzero_si128(); 4];
    for (y, output) in scaled.iter_mut().enumerate() {
        let source = unsafe { coefficients.data.as_ptr().add(y * coefficients.stride) };
        let mut levels = [_mm_setzero_si128(); 4];
        let mut nonzero = _mm_setzero_si128();
        for (x, level) in levels.iter_mut().enumerate().take(N / 8) {
            *level = unsafe { _mm_loadu_si128(source.add(8 * x).cast()) };
            nonzero = _mm_or_si128(nonzero, *level);
        }
        if _mm_testz_si128(nonzero, nonzero) == 1 {
            continue;
        }
        let factors = unsafe { scaling.as_ptr().add(y * N) };
        let mut result = _mm_setzero_si128();
        for (x, (&level, columns)) in levels.iter().zip(any.iter_mut()).enumerate().take(N / 8) {
            let factor = unsafe { _mm_loadl_epi64(factors.add(8 * x).cast()) };
            let value = dequantize_8(quantizer, level, factor);
            unsafe { _mm_storeu_si128(output.as_mut_ptr().add(8 * x).cast(), value) };
            *columns = _mm_or_si128(*columns, value);
            result = _mm_or_si128(result, value);
        }
        if _mm_testz_si128(result, result) == 0 {
            rows = y + 1;
        }
    }
    let mut columns = 0;
    for (x, value) in any.iter().enumerate().take(N / 8) {
        let zero = _mm_movemask_epi8(_mm_cmpeq_epi16(*value, _mm_setzero_si128())) as u32;
        let nonzero = !zero & 0xffff;
        if nonzero != 0 {
            columns = 8 * x + (32 - nonzero.leading_zeros() as usize).div_ceil(2);
        }
    }
    (rows, columns)
}

#[target_feature(enable = "avx2")]
unsafe fn vertical<const N: usize>(
    scaled: &[[i16; N]; N],
    rows: usize,
    columns: usize,
    butterfly: &Butterfly,
    intermediate: &mut [[i16; N]; N],
) {
    let pairs = rows.div_ceil(4).min(N / 4);
    let round = _mm_set1_epi32(64);
    let [even_table, odd_table] = butterfly;
    for chunk in 0..columns.div_ceil(8) {
        let mut interleaved = [[[_mm_setzero_si128(); 2]; 8]; 2];
        for (parity, lanes) in interleaved.iter_mut().enumerate() {
            for (pair, lane) in lanes.iter_mut().enumerate().take(pairs) {
                let first = 4 * pair + parity;
                let row = |frequency: usize| unsafe {
                    _mm_loadu_si128(
                        scaled
                            .as_ptr()
                            .add(frequency)
                            .cast::<i16>()
                            .add(8 * chunk)
                            .cast(),
                    )
                };
                let (a, b) = (row(first), row(first + 2));
                *lane = [_mm_unpacklo_epi16(a, b), _mm_unpackhi_epi16(a, b)];
            }
        }
        for (position, (even_weights, odd_weights)) in
            even_table.iter().zip(odd_table).enumerate().take(N / 2)
        {
            let mut sums = [[_mm_setzero_si128(); 2]; 2];
            for ((sum, lanes), weights) in sums
                .iter_mut()
                .zip(&interleaved)
                .zip([even_weights, odd_weights])
            {
                for (&[low, high], &weight) in lanes.iter().zip(weights).take(pairs) {
                    let weight = _mm_set1_epi32(weight);
                    let [low_sum, high_sum] = sum;
                    *low_sum = _mm_add_epi32(*low_sum, _mm_madd_epi16(low, weight));
                    *high_sum = _mm_add_epi32(*high_sum, _mm_madd_epi16(high, weight));
                }
            }
            let [[even_low, even_high], [odd_low, odd_high]] = sums;
            let scale = |low: __m128i, high: __m128i| {
                _mm_packs_epi32(
                    _mm_srai_epi32::<7>(_mm_add_epi32(low, round)),
                    _mm_srai_epi32::<7>(_mm_add_epi32(high, round)),
                )
            };
            let first = scale(
                _mm_add_epi32(even_low, odd_low),
                _mm_add_epi32(even_high, odd_high),
            );
            let second = scale(
                _mm_sub_epi32(even_low, odd_low),
                _mm_sub_epi32(even_high, odd_high),
            );
            let mut store = |row: usize, value: __m128i| unsafe {
                _mm_storeu_si128(
                    intermediate
                        .as_mut_ptr()
                        .add(row)
                        .cast::<i16>()
                        .add(8 * chunk)
                        .cast(),
                    value,
                )
            };
            store(position, first);
            store(N - 1 - position, second);
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn horizontal<const N: usize>(
    intermediate: &[[i16; N]; N],
    columns: usize,
    pairs: &Pairs,
    shift: u32,
    output: BlockMut<'_, i32>,
) {
    let count = _mm_cvtsi32_si128(shift as i32);
    let round = _mm256_set1_epi32(1 << (shift - 1));
    let used = columns.div_ceil(2).min(N / 2);
    for (y, row) in intermediate.iter().enumerate() {
        let mut sums = [_mm256_setzero_si256(); 4];
        for (pair, weights) in pairs.iter().enumerate().take(used) {
            let (low, high) = row
                .get(2 * pair)
                .zip(row.get(2 * pair + 1))
                .map_or((0, 0), |(&low, &high)| (low, high));
            let values = _mm256_set1_epi32(pack(i32::from(low), i32::from(high)));
            for (part, sum) in sums.iter_mut().enumerate().take(N / 8) {
                let weight = unsafe { _mm256_loadu_si256(weights.as_ptr().add(16 * part).cast()) };
                *sum = _mm256_add_epi32(*sum, _mm256_madd_epi16(values, weight));
            }
        }
        let destination = unsafe { output.data.as_mut_ptr().add(y * output.stride) };
        for (part, sum) in sums.iter().enumerate().take(N / 8) {
            let value = _mm256_sra_epi32(_mm256_add_epi32(*sum, round), count);
            unsafe { _mm256_storeu_si256(destination.add(8 * part).cast(), value) };
        }
    }
}

/// Whether an active sample exceeds `max`.
#[target_feature(enable = "avx2")]
unsafe fn out_of_range(samples: &BlockMut<'_, u16>, max: u16) -> bool {
    let n = samples.size.side();
    let mut any = _mm256_setzero_si256();
    for y in 0..n {
        let row = unsafe { samples.data.as_ptr().add(y * samples.stride) };
        match n {
            4 => {
                let values = unsafe { _mm_loadl_epi64(row.cast()) };
                any = _mm256_or_si256(any, _mm256_zextsi128_si256(values));
            }
            8 => {
                let values = unsafe { _mm_loadu_si128(row.cast()) };
                any = _mm256_or_si256(any, _mm256_zextsi128_si256(values));
            }
            _ => {
                for x in (0..n).step_by(16) {
                    let values = unsafe { _mm256_loadu_si256(row.add(x).cast()) };
                    any = _mm256_or_si256(any, values);
                }
            }
        }
    }
    _mm256_testz_si256(any, _mm256_set1_epi16(!max as i16)) == 0
}

#[inline]
#[target_feature(enable = "avx2")]
fn clip_add(samples: __m256i, residual: __m256i, top: __m256i) -> __m256i {
    let sum = _mm256_adds_epi16(samples, residual);
    _mm256_min_epi16(_mm256_max_epi16(sum, _mm256_setzero_si256()), top)
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn add_row<const N: usize>(destination: *mut u16, residuals: [__m256i; 2], top: __m256i) {
    if N == 8 {
        let samples = _mm256_castsi128_si256(unsafe { _mm_loadu_si128(destination.cast()) });
        let sum = _mm256_castsi256_si128(clip_add(samples, residuals[0], top));
        unsafe { _mm_storeu_si128(destination.cast(), sum) };
        return;
    }
    for (part, &residual) in residuals.iter().enumerate().take(N / 16) {
        let at = unsafe { destination.add(16 * part) };
        let samples = unsafe { _mm256_loadu_si256(at.cast()) };
        unsafe { _mm256_storeu_si256(at.cast(), clip_add(samples, residual, top)) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn add_constant<const N: usize>(value: i32, samples: BlockMut<'_, u16>, max: u16) {
    let residual = _mm256_set1_epi16(value.clamp(-32768, 32767) as i16);
    let top = _mm256_set1_epi16(max as i16);
    for y in 0..N {
        unsafe {
            let row = samples.data.as_mut_ptr().add(y * samples.stride);
            add_row::<N>(row, [residual; 2], top);
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn horizontal_add<const N: usize>(
    intermediate: &[[i16; N]; N],
    columns: usize,
    pairs: &Pairs,
    shift: u32,
    samples: BlockMut<'_, u16>,
    max: u16,
) {
    let count = _mm_cvtsi32_si128(shift as i32);
    let round = _mm256_set1_epi32(1 << (shift - 1));
    let top = _mm256_set1_epi16(max as i16);
    let used = columns.div_ceil(2).min(N / 2);
    for (y, row) in intermediate.iter().enumerate() {
        let mut sums = [round; 4];
        for (pair, weights) in pairs.iter().enumerate().take(used) {
            let (low, high) = row
                .get(2 * pair)
                .zip(row.get(2 * pair + 1))
                .map_or((0, 0), |(&low, &high)| (low, high));
            let values = _mm256_set1_epi32(pack(i32::from(low), i32::from(high)));
            for (part, sum) in sums.iter_mut().enumerate().take(N / 8) {
                let weight = unsafe { _mm256_loadu_si256(weights.as_ptr().add(16 * part).cast()) };
                *sum = _mm256_add_epi32(*sum, _mm256_madd_epi16(values, weight));
            }
        }
        let [a, b, c, d] = sums;
        let narrow = |low: __m256i, high: __m256i| {
            _mm256_permute4x64_epi64::<0b1101_1000>(_mm256_packs_epi32(
                _mm256_sra_epi32(low, count),
                _mm256_sra_epi32(high, count),
            ))
        };
        let residuals = [
            narrow(a, b),
            if N == 32 {
                narrow(c, d)
            } else {
                _mm256_setzero_si256()
            },
        ];
        unsafe {
            let destination = samples.data.as_mut_ptr().add(y * samples.stride);
            add_row::<N>(destination, residuals, top);
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn add_rows_4(rows: [__m128i; 4], samples: BlockMut<'_, u16>, max: u16) {
    let top = _mm_set1_epi16(max as i16);
    let [a, b, c, d] = rows;
    for (half, residual) in [_mm_packs_epi32(a, b), _mm_packs_epi32(c, d)]
        .into_iter()
        .enumerate()
    {
        unsafe {
            let first = samples.data.as_mut_ptr().add(2 * half * samples.stride);
            let second = first.add(samples.stride);
            let current = _mm_unpacklo_epi64(
                _mm_loadl_epi64(first.cast()),
                _mm_loadl_epi64(second.cast()),
            );
            let sum = _mm_adds_epi16(current, residual);
            let sum = _mm_min_epi16(_mm_max_epi16(sum, _mm_setzero_si128()), top);
            _mm_storel_epi64(first.cast(), sum);
            _mm_storel_epi64(second.cast(), _mm_unpackhi_epi64(sum, sum));
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn transform_4(
    quantizer: Quantizer,
    coefficients: Block<'_, i16>,
    factors: &[u8; 16],
    table: &Pairs,
    output: BlockMut<'_, i32>,
) {
    let rows = unsafe { transform_rows_4(quantizer, coefficients, factors, table) };
    for (y, row) in rows.into_iter().enumerate() {
        unsafe { _mm_storeu_si128(output.data.as_mut_ptr().add(y * output.stride).cast(), row) };
    }
}

#[target_feature(enable = "avx2")]
unsafe fn transform_rows_4(
    quantizer: Quantizer,
    coefficients: Block<'_, i16>,
    factors: &[u8; 16],
    table: &Pairs,
) -> [__m128i; 4] {
    let mut levels = [_mm_setzero_si128(); 2];
    for (half, level) in levels.iter_mut().enumerate() {
        let first = unsafe {
            _mm_loadl_epi64(
                coefficients
                    .data
                    .as_ptr()
                    .add(2 * half * coefficients.stride)
                    .cast(),
            )
        };
        let second = unsafe {
            _mm_loadl_epi64(
                coefficients
                    .data
                    .as_ptr()
                    .add((2 * half + 1) * coefficients.stride)
                    .cast(),
            )
        };
        *level = _mm_unpacklo_epi64(first, second);
    }
    let mut scaled = [_mm_setzero_si128(); 2];
    for (half, (value, &level)) in scaled.iter_mut().zip(&levels).enumerate() {
        let factor = unsafe { _mm_loadl_epi64(factors.as_ptr().add(8 * half).cast()) };
        *value = dequantize_8(quantizer, level, factor);
    }
    let pairs = scaled.map(|rows| _mm_unpacklo_epi16(rows, _mm_unpackhi_epi64(rows, rows)));
    let round = _mm_set1_epi32(64);
    let mut columns = [_mm_setzero_si128(); 4];
    for (position, column) in columns.iter_mut().enumerate() {
        let mut sum = round;
        for (&values, weights) in pairs.iter().zip(table) {
            let (low, high) = weights
                .get(2 * position)
                .zip(weights.get(2 * position + 1))
                .map_or((0, 0), |(&low, &high)| (low, high));
            let weight = _mm_set1_epi32(pack(i32::from(low), i32::from(high)));
            sum = _mm_add_epi32(sum, _mm_madd_epi16(values, weight));
        }
        *column = _mm_srai_epi32::<7>(sum);
    }
    let first = _mm_packs_epi32(columns[0], columns[1]);
    let second = _mm_packs_epi32(columns[2], columns[3]);
    let mut intermediate = [[0i16; 4]; 4];
    unsafe {
        _mm_storeu_si128(intermediate.as_mut_ptr().cast(), first);
        _mm_storeu_si128(intermediate.as_mut_ptr().add(2).cast(), second);
    }
    let count = _mm_cvtsi32_si128(quantizer.shift as i32);
    let round = _mm_set1_epi32(1 << (quantizer.shift - 1));
    let [low, high, ..] = table;
    let low = unsafe { _mm_loadu_si128(low.as_ptr().cast()) };
    let high = unsafe { _mm_loadu_si128(high.as_ptr().cast()) };
    intermediate.map(|[a, b, c, d]| {
        let first = _mm_madd_epi16(_mm_set1_epi32(pack(i32::from(a), i32::from(b))), low);
        let second = _mm_madd_epi16(_mm_set1_epi32(pack(i32::from(c), i32::from(d))), high);
        _mm_sra_epi32(_mm_add_epi32(_mm_add_epi32(first, second), round), count)
    })
}

#[target_feature(enable = "avx2")]
unsafe fn add(
    prediction: Option<Block<'_, u16>>,
    residual: Block<'_, i32>,
    output: BlockMut<'_, u16>,
    max: u16,
) {
    let n = output.size.side();
    let destination = output.data.as_mut_ptr();
    let (source, source_stride) = match prediction {
        Some(block) => (block.data.as_ptr(), block.stride),
        None => (destination.cast_const(), output.stride),
    };
    let low = _mm256_set1_epi32(-65536);
    let high = _mm256_set1_epi32(65536);
    let top = _mm256_set1_epi32(i32::from(max));
    let zero = _mm256_setzero_si256();
    for y in 0..n {
        let source = unsafe { source.add(y * source_stride) };
        let residuals = unsafe { residual.data.as_ptr().add(y * residual.stride) };
        let destination = unsafe { destination.add(y * output.stride) };
        if n == 4 {
            let samples = _mm_cvtepu16_epi32(unsafe { _mm_loadl_epi64(source.cast()) });
            let values = unsafe { _mm_loadu_si128(residuals.cast()) };
            let values = _mm_min_epi32(
                _mm_max_epi32(values, _mm256_castsi256_si128(low)),
                _mm256_castsi256_si128(high),
            );
            let sum = _mm_min_epi32(
                _mm_max_epi32(_mm_add_epi32(samples, values), _mm_setzero_si128()),
                _mm256_castsi256_si128(top),
            );
            unsafe { _mm_storel_epi64(destination.cast(), _mm_packus_epi32(sum, sum)) };
            continue;
        }
        for x in (0..n).step_by(8) {
            let samples = _mm256_cvtepu16_epi32(unsafe { _mm_loadu_si128(source.add(x).cast()) });
            let values = unsafe { _mm256_loadu_si256(residuals.add(x).cast()) };
            let values = _mm256_min_epi32(_mm256_max_epi32(values, low), high);
            let sum = _mm256_min_epi32(
                _mm256_max_epi32(_mm256_add_epi32(samples, values), zero),
                top,
            );
            let packed = _mm256_permute4x64_epi64::<0b1000>(_mm256_packus_epi32(sum, sum));
            unsafe { _mm_storeu_si128(destination.add(x).cast(), _mm256_castsi256_si128(packed)) };
        }
    }
}
