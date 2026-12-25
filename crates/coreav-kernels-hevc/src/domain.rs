/// A rejected kernel input. No error reads or retains external state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Only 8-bit and 10-bit samples are supported.
    BitDepth,
    /// Transform blocks must be square with side 4, 8, 16 or 32.
    BlockSize,
    /// An intra prediction mode must be in 0..=34.
    IntraMode,
    /// A stride, slice length or checked address is invalid.
    Buffer,
    /// A reference or prediction sample is outside its declared sample domain.
    Sample,
    /// QP is outside 0..=51 + 6 * (bit depth - 8).
    Qp,
    /// A supplied effective scaling factor is zero.
    Scaling,
    /// The transform type is not valid for this block size.
    Transform,
    /// An inter rectangle has invalid dimensions or incompatible geometry.
    Rectangle,
    /// Effective prediction weights or their denominators are invalid.
    Weight,
}

/// Maps an effective 4:2:0 chroma QP index using H.265 Table 8-10.
pub fn chroma_qp_index(index: i32) -> Result<i32, Error> {
    if !(-24..=63).contains(&index) {
        return Err(Error::Qp);
    }
    Ok(match index {
        30..=43 => *[29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37]
            .get((index - 30) as usize)
            .ok_or(Error::Qp)?,
        44.. => index - 6,
        _ => index,
    })
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u16 {}
}

/// The type that stores a sample: `u8` holds samples of 8 bits, `u16` those of either depth.
pub trait Sample:
    sealed::Sealed + Copy + Default + Ord + core::fmt::Debug + Send + Sync + 'static
{
    /// The bits of the type.
    const BITS: u32;

    /// Stores a value that the type can hold, as every value clipped to the sample range is.
    fn narrow(value: u16) -> Self;

    /// Returns the value of the sample.
    fn widen(self) -> u16;

    /// Copies the values of a row of samples to a row of the same length.
    fn widen_row(row: &[Self], values: &mut [u16]);
}

impl Sample for u8 {
    const BITS: u32 = u8::BITS;

    #[inline(always)]
    fn narrow(value: u16) -> Self {
        value as u8
    }

    #[inline(always)]
    fn widen(self) -> u16 {
        u16::from(self)
    }

    #[inline(always)]
    fn widen_row(row: &[Self], values: &mut [u16]) {
        for (value, &sample) in values.iter_mut().zip(row) {
            *value = u16::from(sample);
        }
    }
}

impl Sample for u16 {
    const BITS: u32 = u16::BITS;

    #[inline(always)]
    fn narrow(value: u16) -> Self {
        value
    }

    #[inline(always)]
    fn widen(self) -> u16 {
        self
    }

    #[inline(always)]
    fn widen_row(row: &[Self], values: &mut [u16]) {
        values.copy_from_slice(row);
    }
}

/// Sample depth admitted by Main and Main10.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitDepth(u8);

impl BitDepth {
    /// Checks a depth of 8 or 10 bits.
    pub fn new(bits: u8) -> Result<Self, Error> {
        match bits {
            8 | 10 => Ok(Self(bits)),
            _ => Err(Error::BitDepth),
        }
    }

    /// Returns the number of bits per sample.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns the largest sample value.
    pub const fn max_sample(self) -> u16 {
        (1 << self.0) - 1
    }

    /// Refuses a type that cannot hold every sample of this depth.
    #[inline(always)]
    pub(crate) fn check<S: Sample>(self) -> Result<(), Error> {
        if S::BITS == 8 && self.0 != 8 {
            return Err(Error::BitDepth);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn clip(self, sample: i64) -> u16 {
        sample.clamp(0, i64::from(self.max_sample())) as u16
    }
}

/// A supported square transform or prediction block size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockSize(u8);

impl BlockSize {
    /// Checks a side length of 4, 8, 16 or 32 samples.
    pub fn new(side: usize) -> Result<Self, Error> {
        match side {
            4 | 8 | 16 | 32 => Ok(Self(side as u8)),
            _ => Err(Error::BlockSize),
        }
    }

    /// Returns the side length in samples.
    pub const fn side(self) -> usize {
        self.0 as usize
    }

    #[inline]
    pub(crate) fn log2(self) -> u32 {
        self.0.ilog2()
    }
}

/// A resolved prediction mode, including the caller's chroma-mode derivation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraMode(u8);

impl IntraMode {
    /// Checks a mode: planar is 0, DC is 1, angular modes are 2..=34.
    pub fn new(mode: u8) -> Result<Self, Error> {
        if mode <= 34 {
            Ok(Self(mode))
        } else {
            Err(Error::IntraMode)
        }
    }

    /// Returns the normative mode number.
    pub const fn number(self) -> u8 {
        self.0
    }
}

/// Selects luma boundary filtering or 4:2:0 chroma prediction semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Component {
    /// Luma samples.
    Luma,
    /// Either chroma component; both use identical kernel rules.
    Chroma,
}

/// A checked borrowed square block; padding is never read by a kernel.
#[derive(Clone, Copy, Debug)]
pub struct Block<'a, T> {
    pub(crate) data: &'a [T],
    pub(crate) stride: usize,
    pub(crate) size: BlockSize,
}

fn check_buffer(len: usize, stride: usize, size: BlockSize) -> Result<(), Error> {
    let n = size.side();
    let required = (n - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(n))
        .ok_or(Error::Buffer)?;
    if stride < n || len < required {
        return Err(Error::Buffer);
    }
    Ok(())
}

impl<'a, T> Block<'a, T> {
    /// Checks stride and the last active sample, including address overflow.
    pub fn new(data: &'a [T], stride: usize, size: BlockSize) -> Result<Self, Error> {
        check_buffer(data.len(), stride, size)?;
        Ok(Self { data, stride, size })
    }

    /// Returns the checked square size.
    pub const fn size(&self) -> BlockSize {
        self.size
    }
}

impl<T: Copy> Block<'_, T> {
    pub(crate) fn at(&self, x: usize, y: usize) -> Result<T, Error> {
        self.data
            .get(y * self.stride + x)
            .copied()
            .ok_or(Error::Buffer)
    }
}

#[inline]
pub(crate) fn check_rectangle(
    len: usize,
    stride: usize,
    width: usize,
    height: usize,
) -> Result<(), Error> {
    if width == 0 || height == 0 || width > i32::MAX as usize || height > i32::MAX as usize {
        return Err(Error::Buffer);
    }
    let required = (height - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(width))
        .ok_or(Error::Buffer)?;
    if stride < width || len < required {
        return Err(Error::Buffer);
    }
    Ok(())
}

/// A checked row-major inter rectangle, with each dimension in 1..=64.
#[derive(Clone, Copy, Debug)]
pub struct Rect<'a, T> {
    pub(crate) data: &'a [T],
    pub(crate) stride: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl<'a, T> Rect<'a, T> {
    /// Checks the dimensions, stride and last active sample; padding is ignored.
    pub fn new(data: &'a [T], stride: usize, width: usize, height: usize) -> Result<Self, Error> {
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err(Error::Rectangle);
        }
        check_rectangle(data.len(), stride, width, height)?;
        Ok(Self {
            data,
            stride,
            width,
            height,
        })
    }

    /// Returns the width in component samples.
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Returns the height in component samples.
    pub const fn height(&self) -> usize {
        self.height
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<T: Copy> Rect<'_, T> {
    pub(crate) fn at(&self, x: usize, y: usize) -> Result<T, Error> {
        self.data
            .get(y * self.stride + x)
            .copied()
            .ok_or(Error::Buffer)
    }
}

/// A checked caller-owned inter output rectangle; padding is never modified.
#[derive(Debug)]
pub struct RectMut<'a, T> {
    pub(crate) data: &'a mut [T],
    pub(crate) stride: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl<'a, T> RectMut<'a, T> {
    /// Checks dimensions in 1..=64, stride and the last active sample.
    pub fn new(
        data: &'a mut [T],
        stride: usize,
        width: usize,
        height: usize,
    ) -> Result<Self, Error> {
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err(Error::Rectangle);
        }
        check_rectangle(data.len(), stride, width, height)?;
        Ok(Self {
            data,
            stride,
            width,
            height,
        })
    }

    /// Returns the width in component samples.
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Returns the height in component samples.
    pub const fn height(&self) -> usize {
        self.height
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn put(&mut self, x: usize, y: usize, value: T) -> Result<(), Error> {
        *self
            .data
            .get_mut(y * self.stride + x)
            .ok_or(Error::Buffer)? = value;
        Ok(())
    }
}

/// A checked caller-provided output block; padding is left unchanged.
#[derive(Debug)]
pub struct BlockMut<'a, T> {
    pub(crate) data: &'a mut [T],
    pub(crate) stride: usize,
    pub(crate) size: BlockSize,
}

impl<'a, T> BlockMut<'a, T> {
    /// Checks stride and the last active sample, including address overflow.
    pub fn new(data: &'a mut [T], stride: usize, size: BlockSize) -> Result<Self, Error> {
        check_buffer(data.len(), stride, size)?;
        Ok(Self { data, stride, size })
    }

    /// Returns the checked square size.
    pub const fn size(&self) -> BlockSize {
        self.size
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn put(&mut self, x: usize, y: usize, value: T) -> Result<(), Error> {
        *self
            .data
            .get_mut(y * self.stride + x)
            .ok_or(Error::Buffer)? = value;
        Ok(())
    }
}

/// Reports whether every sample fits the bit depth.
#[doc(hidden)]
pub fn samples_fit<S: Sample>(depth: BitDepth, samples: &[S]) -> bool {
    #[cfg(all(not(feature = "scalar"), target_arch = "x86_64"))]
    if let Some(vector) = crate::simd::Avx2::detect() {
        let source = crate::simd::Source::new(samples, samples.len(), samples.len(), 1);
        return source.map_or(samples.is_empty(), |source| !vector.exceeds(source, depth));
    }
    !exceeds(samples, depth.max_sample())
}

/// Whether a kernel refuses `samples` because one is above `max`.
///
/// Only builds with debug assertions look. Every kernel keeps samples that fit the depth within
/// it. One that does not fit can only change output values or make a later step return an error:
/// no kernel derives an address or a length from a sample.
pub(crate) fn refuses<S: Sample>(samples: &[S], max: u16) -> bool {
    cfg!(debug_assertions) && exceeds(samples, max)
}

/// Whether a sample is above `max`, the largest sample of a depth. Eight bits hold none that is.
pub(crate) fn exceeds<S: Sample>(samples: &[S], max: u16) -> bool {
    if S::BITS == 8 {
        return false;
    }
    let peak = samples
        .iter()
        .fold(S::default(), |peak, &sample| peak.max(sample));
    peak.widen() > max
}

#[cfg(test)]
mod tests {
    use super::exceeds;

    #[test]
    fn exceeds_finds_one_out_of_range_sample_at_every_position() {
        for max in [255u16, 1023] {
            let mut samples = [max; 80];
            for length in 0..=samples.len() {
                let depth = super::BitDepth::new(max.count_ones() as u8).unwrap();
                assert!(!exceeds(&samples[..length], max));
                assert!(super::samples_fit(depth, &samples[..length]));
                for position in 0..length {
                    samples[position] = max + 1;
                    assert!(exceeds(&samples[..length], max));
                    assert!(!super::samples_fit(depth, &samples[..length]));
                    samples[position] = u16::MAX;
                    assert!(exceeds(&samples[..length], max));
                    samples[position] = max;
                }
            }
        }
    }
}
