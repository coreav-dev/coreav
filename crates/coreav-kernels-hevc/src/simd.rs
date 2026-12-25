use std::sync::OnceLock;

pub(crate) use interpolate::{BLOCK_SCRATCH_BYTES, Block, Source, halves, halves_ref};
use interpolate::{load, store};

mod combine;
mod deblock;
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod fence;
mod interpolate;
mod inverse;
mod loop_filter;

#[derive(Clone, Copy)]
pub(super) struct Avx2(());

impl Avx2 {
    #[inline]
    pub(super) fn detect() -> Option<Self> {
        static CAPABILITY: OnceLock<Option<Avx2>> = OnceLock::new();
        *CAPABILITY.get_or_init(|| std::is_x86_feature_detected!("avx2").then_some(Self(())))
    }
}
