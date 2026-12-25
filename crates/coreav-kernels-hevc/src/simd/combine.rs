use super::{Avx2, store};
use crate::inter::Combine;
use crate::{Error, Rect, RectMut, Sample};
use core::arch::x86_64::*;

impl Avx2 {
    pub(crate) fn validate_combine(
        self,
        first: Rect<'_, i32>,
        second: Option<Rect<'_, i32>>,
        minimum: i32,
        maximum: i32,
    ) -> Result<(), Error> {
        unsafe { validate_predictors(first, second, minimum, maximum) }
    }

    pub(crate) fn combine<S: Sample>(
        self,
        combine: Combine,
        first: Rect<'_, i32>,
        second: Option<Rect<'_, i32>>,
        output: RectMut<'_, S>,
    ) -> Result<(), Error> {
        unsafe { combine_block(combine, first, second, output) }
    }

    #[cfg(test)]
    pub(crate) fn combine_samples_in_range(
        self,
        samples: &[i32],
        minimum: i32,
        maximum: i32,
    ) -> bool {
        unsafe { samples_in_range(samples, minimum, maximum) }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn validate_predictors(
    first: Rect<'_, i32>,
    second: Option<Rect<'_, i32>>,
    minimum: i32,
    maximum: i32,
) -> Result<(), Error> {
    for input in [Some(first), second].into_iter().flatten() {
        for row in input.data.chunks(input.stride).take(input.height) {
            let samples = row.get(..input.width).ok_or(Error::Buffer)?;
            if !unsafe { samples_in_range(samples, minimum, maximum) } {
                return Err(Error::Sample);
            }
        }
    }
    Ok(())
}

#[target_feature(enable = "avx2")]
unsafe fn combine_block<S: Sample>(
    combine: Combine,
    first: Rect<'_, i32>,
    second: Option<Rect<'_, i32>>,
    output: RectMut<'_, S>,
) -> Result<(), Error> {
    let width = output.width;
    let rows = output.data.chunks_mut(output.stride).take(output.height);
    let mut firsts = first.data.chunks(first.stride);
    let mut seconds = second.map(|other| other.data.chunks(other.stride));
    for row in rows {
        let destination = row.get_mut(..width).ok_or(Error::Buffer)?;
        let first = firsts
            .next()
            .and_then(|row| row.get(..width))
            .ok_or(Error::Buffer)?;
        let second = match seconds.as_mut() {
            Some(rows) => Some(
                rows.next()
                    .and_then(|row| row.get(..width))
                    .ok_or(Error::Buffer)?,
            ),
            None => None,
        };
        unsafe { combine_row(combine, first, second, destination) };
    }
    Ok(())
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn combine_row<S: Sample>(
    combine: Combine,
    first: &[i32],
    second: Option<&[i32]>,
    output: &mut [S],
) {
    let first_weight = _mm256_set1_epi32(combine.weights[0]);
    let second_weight = _mm256_set1_epi32(combine.weights[1]);
    let add = _mm256_set1_epi32(combine.add);
    let offset = _mm256_set1_epi32(combine.offset);
    let maximum = _mm256_set1_epi32(combine.maximum);
    let count = _mm_cvtsi32_si128(i32::from(combine.shift));
    let lanes = output.len() / 8 * 8;
    for x in (0..lanes).step_by(8) {
        let mut sum = _mm256_mullo_epi32(
            unsafe { _mm256_loadu_si256(first.as_ptr().add(x).cast()) },
            first_weight,
        );
        if let Some(second) = second {
            sum = _mm256_add_epi32(
                sum,
                _mm256_mullo_epi32(
                    unsafe { _mm256_loadu_si256(second.as_ptr().add(x).cast()) },
                    second_weight,
                ),
            );
        }
        let value = _mm256_add_epi32(_mm256_sra_epi32(_mm256_add_epi32(sum, add), count), offset);
        let value = _mm256_min_epi32(_mm256_max_epi32(value, _mm256_setzero_si256()), maximum);
        let packed = _mm256_packus_epi32(value, value);
        let packed = _mm256_permute4x64_epi64::<0x08>(packed);
        unsafe { store::<S, 8>(output.as_mut_ptr().add(x), packed) };
    }
    for x in lanes..output.len() {
        let other = second.and_then(|row| row.get(x)).copied().unwrap_or(0);
        if let (Some(&sample), Some(value)) = (first.get(x), output.get_mut(x)) {
            *value = S::narrow(combine.sample(sample, other));
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn samples_in_range(samples: &[i32], minimum: i32, maximum: i32) -> bool {
    let minimum_vector = _mm256_set1_epi32(minimum);
    let maximum_vector = _mm256_set1_epi32(maximum);
    let mut invalid = _mm256_setzero_si256();
    let mut groups = samples.chunks_exact(8);
    for group in groups.by_ref() {
        let values = unsafe { _mm256_loadu_si256(group.as_ptr().cast()) };
        invalid = _mm256_or_si256(
            invalid,
            _mm256_or_si256(
                _mm256_cmpgt_epi32(minimum_vector, values),
                _mm256_cmpgt_epi32(values, maximum_vector),
            ),
        );
    }
    _mm256_movemask_epi8(invalid) == 0
        && groups
            .remainder()
            .iter()
            .all(|value| (minimum..=maximum).contains(value))
}

#[test]
fn range_validation_checks_every_lane_without_reading_padding() {
    let Some(vector) = Avx2::detect() else {
        assert!(!std::is_x86_feature_detected!("avx2"));
        return;
    };
    for (minimum, maximum) in [(-16830, 33150), (-16880, 33247)] {
        for width in 0..=64 {
            for offset in 0..8 {
                let mut storage = std::vec![i32::MAX; offset + width];
                let row = &mut storage[offset..];
                for (index, value) in row.iter_mut().enumerate() {
                    *value = if index % 2 == 0 { minimum } else { maximum };
                }
                assert!(vector.combine_samples_in_range(row, minimum, maximum));
                for lane in 0..width {
                    let saved = row[lane];
                    for value in [minimum - 1, maximum + 1, i32::MIN, i32::MAX] {
                        row[lane] = value;
                        assert!(!vector.combine_samples_in_range(row, minimum, maximum));
                    }
                    row[lane] = saved;
                }
            }
        }
    }
}
