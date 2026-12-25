use super::Avx2;
use crate::{
    BitDepth, Error, Sample,
    filter::{check_block, check_edge_block},
};
use core::arch::x86_64::*;

#[test]
fn runtime_detection_reaches_the_vector_filters() {
    if std::is_x86_feature_detected!("avx2") {
        assert!(Avx2::detect().is_some());
    }
}

#[test]
fn changed_sample_totals_pass_the_32_bit_range() {
    #[target_feature(enable = "avx2")]
    fn count(start: u32, lanes: usize) -> u64 {
        let changed = _mm256_set1_epi64x(i64::from(start));
        let value = _mm256_set1_epi16(1);
        total(tally(changed, _mm256_setzero_si256(), value, lanes))
    }
    if Avx2::detect().is_some() {
        for lanes in 0..=16 {
            let expected = 4 * u64::from(u32::MAX) + lanes as u64;
            assert_eq!(unsafe { count(u32::MAX, lanes) }, expected);
        }
    }
}

impl Avx2 {
    pub(crate) fn sao_band<S: Sample>(
        self,
        depth: BitDepth,
        samples: &mut [S],
        stride: usize,
        size: [usize; 2],
        offsets: [i16; 4],
        position: u8,
    ) -> Result<u64, Error> {
        check_block(samples.len(), stride, size)?;
        if size.contains(&0) {
            return Ok(0);
        }
        let kernel = Band {
            shift: depth.bits() - 5,
            position,
        };
        let block = Rows {
            source: samples.as_ptr(),
            neighbours: [samples.as_ptr(); 2],
            output: samples.as_mut_ptr(),
            stride,
            size,
        };
        unsafe { band(block, depth, offsets, kernel) }
    }

    pub(crate) fn sao_edge_row<S: Sample>(
        self,
        depth: BitDepth,
        source: &[S],
        neighbours: [&[S]; 2],
        output: &mut [S],
        offsets: [i16; 4],
    ) -> Result<u64, Error> {
        if source.len() != output.len() || neighbours.iter().any(|row| row.len() != source.len()) {
            return Err(Error::Buffer);
        }
        let block = Rows {
            source: source.as_ptr(),
            neighbours: neighbours.map(<[S]>::as_ptr),
            output: output.as_mut_ptr(),
            stride: source.len(),
            size: [source.len(), 1],
        };
        unsafe { edge(block, depth, offsets) }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one block's two windows, geometry and offsets"
    )]
    pub(crate) fn sao_edge<S: Sample>(
        self,
        depth: BitDepth,
        source: &[S],
        [start, neighbour]: [usize; 2],
        output: &mut [S],
        stride: usize,
        size: [usize; 2],
        offsets: [i16; 4],
    ) -> Result<u64, Error> {
        check_edge_block(source.len(), [start, neighbour], output.len(), stride, size)?;
        if size.contains(&0) {
            return Ok(0);
        }
        let block = unsafe {
            Rows {
                source: source.as_ptr().add(start),
                neighbours: [
                    source.as_ptr().add(start - neighbour),
                    source.as_ptr().add(start + neighbour),
                ],
                output: output.as_mut_ptr(),
                stride,
                size,
            }
        };
        unsafe { edge(block, depth, offsets) }
    }
}

#[derive(Clone, Copy)]
struct Rows<S> {
    source: *const S,
    neighbours: [*const S; 2],
    output: *mut S,
    stride: usize,
    size: [usize; 2],
}

#[derive(Clone, Copy)]
struct Band {
    shift: u8,
    position: u8,
}

#[target_feature(enable = "avx2")]
unsafe fn load<S: Sample>(source: *const S, lanes: usize) -> __m256i {
    match lanes {
        16 => unsafe { super::load::<S, 16>(source) },
        8 => _mm256_zextsi128_si256(_mm256_castsi256_si128(unsafe {
            super::load::<S, 8>(source)
        })),
        _ => {
            let mut lane = [0u16; 8];
            for (index, sample) in lane.iter_mut().enumerate().take(lanes) {
                *sample = unsafe { source.add(index).read() }.widen();
            }
            _mm256_zextsi128_si256(unsafe { _mm_loadu_si128(lane.as_ptr().cast()) })
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn store<S: Sample>(output: *mut S, lanes: usize, value: __m256i) {
    match lanes {
        16 => unsafe { super::store::<S, 16>(output, value) },
        8 => unsafe { super::store::<S, 8>(output, value) },
        _ => {
            let mut lane = [0u16; 8];
            unsafe { _mm_storeu_si128(lane.as_mut_ptr().cast(), _mm256_castsi256_si128(value)) };
            for (index, sample) in lane.iter().enumerate().take(lanes) {
                unsafe { output.add(index).write(S::narrow(*sample)) };
            }
        }
    }
}

#[inline]
const fn group(remaining: usize) -> usize {
    match remaining {
        16.. => 16,
        8..16 => 8,
        _ => remaining,
    }
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn table(entries: [i8; 16]) -> __m256i {
    _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(entries.as_ptr().cast()) })
}

#[inline]
#[target_feature(enable = "avx2")]
fn select(table: __m256i, index: __m256i) -> __m256i {
    _mm256_srai_epi16::<8>(_mm256_slli_epi16::<8>(_mm256_shuffle_epi8(table, index)))
}

static ACTIVE: [[u16; 16]; 2] = [[1; 16], [0; 16]];

/// Adds the lanes below `count` where `original` and `value` differ to 64-bit totals.
#[inline]
#[target_feature(enable = "avx2")]
fn tally(changed: __m256i, original: __m256i, value: __m256i, count: usize) -> __m256i {
    let active = unsafe {
        let lanes = ACTIVE.as_ptr().cast::<u16>();
        _mm256_loadu_si256(lanes.add(16 - count.min(16)).cast())
    };
    let differs = _mm256_andnot_si256(_mm256_cmpeq_epi16(original, value), active);
    _mm256_add_epi64(changed, _mm256_sad_epu8(differs, _mm256_setzero_si256()))
}

#[inline]
#[target_feature(enable = "avx2")]
fn total(changed: __m256i) -> u64 {
    let half = _mm_add_epi64(
        _mm256_castsi256_si128(changed),
        _mm256_extracti128_si256::<1>(changed),
    );
    let sum = _mm_add_epi64(half, _mm_unpackhi_epi64(half, half));
    _mm_cvtsi128_si64(sum) as u64
}

#[target_feature(enable = "avx2")]
unsafe fn band<S: Sample>(
    block: Rows<S>,
    depth: BitDepth,
    [first, second, third, fourth]: [i16; 4],
    Band { shift, position }: Band,
) -> Result<u64, Error> {
    let mut entries = [0; 16];
    [entries[0], entries[1], entries[2], entries[3]] =
        [first as i8, second as i8, third as i8, fourth as i8];
    let offsets = unsafe { table(entries) };
    let maximum = _mm256_set1_epi16(depth.max_sample() as i16);
    let shift = _mm_cvtsi32_si128(i32::from(shift));
    let position = _mm256_set1_epi16(i16::from(position));
    let mut seen = _mm256_setzero_si256();
    let mut changed = _mm256_setzero_si256();
    for y in 0..block.size[1] {
        let mut x = 0;
        while x < block.size[0] {
            let count = group(block.size[0] - x);
            let output = unsafe { block.output.add(y * block.stride + x) };
            let original = unsafe { load(output, count) };
            if cfg!(debug_assertions) {
                seen = _mm256_or_si256(seen, original);
            }
            let index = _mm256_and_si256(
                _mm256_sub_epi16(_mm256_srl_epi16(original, shift), position),
                _mm256_set1_epi16(31),
            );
            let offset = select(offsets, _mm256_adds_epu8(index, _mm256_set1_epi8(0x70)));
            let value = _mm256_min_epi16(
                _mm256_max_epi16(_mm256_add_epi16(original, offset), _mm256_setzero_si256()),
                maximum,
            );
            if cfg!(debug_assertions) {
                changed = tally(changed, original, value, count);
            }
            unsafe { store(output, count, value) };
            x += count;
        }
    }
    if cfg!(debug_assertions) && _mm256_testc_si256(maximum, seen) == 0 {
        return Err(Error::Sample);
    }
    Ok(total(changed))
}

#[target_feature(enable = "avx2")]
unsafe fn edge<S: Sample>(
    block: Rows<S>,
    depth: BitDepth,
    [valley, concave, convex, peak]: [i16; 4],
) -> Result<u64, Error> {
    let mut entries = [0; 16];
    [entries[0], entries[1], entries[3], entries[4]] =
        [valley as i8, concave as i8, convex as i8, peak as i8];
    let offsets = unsafe { table(entries) };
    let maximum = _mm256_set1_epi16(depth.max_sample() as i16);
    let mut seen = _mm256_setzero_si256();
    let mut changed = _mm256_setzero_si256();
    for y in 0..block.size[1] {
        let mut x = 0;
        while x < block.size[0] {
            let count = group(block.size[0] - x);
            let at = y * block.stride + x;
            let original = unsafe { load(block.source.add(at), count) };
            let mut index = _mm256_set1_epi16(2);
            if cfg!(debug_assertions) {
                seen = _mm256_or_si256(seen, original);
            }
            for row in block.neighbours {
                let neighbour = unsafe { load(row.add(at), count) };
                if cfg!(debug_assertions) {
                    seen = _mm256_or_si256(seen, neighbour);
                }
                index = _mm256_add_epi16(
                    index,
                    _mm256_sub_epi16(
                        _mm256_cmpgt_epi16(neighbour, original),
                        _mm256_cmpgt_epi16(original, neighbour),
                    ),
                );
            }
            let offset = select(offsets, index);
            let value = _mm256_min_epi16(
                _mm256_max_epi16(_mm256_add_epi16(original, offset), _mm256_setzero_si256()),
                maximum,
            );
            if cfg!(debug_assertions) {
                changed = tally(changed, original, value, count);
            }
            unsafe { store(block.output.add(at), count, value) };
            x += count;
        }
    }
    if cfg!(debug_assertions) && _mm256_testc_si256(maximum, seen) == 0 {
        return Err(Error::Sample);
    }
    Ok(total(changed))
}
