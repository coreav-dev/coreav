use core::mem::MaybeUninit;

use crate::copy::copy;
use crate::symbols::{memcpy, memmove};

const LONGEST: usize = if cfg!(miri) { 200 } else { 1100 };

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 131 + i / 251 + 1) as u8).collect()
}

fn lengths() -> impl Iterator<Item = usize> {
    (0..=LONGEST).chain([4096, 4097, 8191, 70_003])
}

#[test]
fn every_length_and_offset_matches_a_plain_copy() {
    let offsets = if cfg!(miri) { 3 } else { 17 };
    for len in lengths() {
        let source = pattern(len + 64);
        let mut held = vec![0xA5_u8; len + 64];
        for from in 0..offsets {
            for to in 0..offsets {
                held.fill(0xA5);
                let mut expected = held.clone();
                for (e, s) in expected[to..to + len].iter_mut().zip(&source[from..]) {
                    *e = *s;
                }
                // SAFETY: both slices hold `len` bytes past these offsets.
                unsafe { copy(held.as_mut_ptr().add(to), source.as_ptr().add(from), len) };
                assert!(held == expected, "len {len} from {from} to {to}");
            }
        }
    }
}

#[test]
fn overlapping_ranges_move_in_both_directions() {
    let step = if cfg!(miri) { 23 } else { 1 };
    for len in (0..=LONGEST)
        .step_by(if cfg!(miri) { 7 } else { 13 })
        .chain([64, 65, 128, 129])
    {
        let whole = pattern(3 * len + 1);
        for to in (0..=2 * len).step_by(step) {
            let mut held = whole.clone();
            let mut expected = whole.clone();
            expected[to..to + len].copy_from_slice(&whole[len..2 * len]);
            let base = held.as_mut_ptr();
            // SAFETY: `held` has more than `3 * len` bytes and `to` is at most `2 * len`.
            unsafe { copy(base.add(to), base.add(len), len) };
            assert!(held == expected, "len {len} from {len} to {to}");
        }
    }
}

#[test]
fn uninitialized_bytes_and_pointers_are_copied_as_they_are() {
    let value = 7_u32;
    let mut from = [const { MaybeUninit::<(u8, &u32)>::uninit() }; 40];
    for slot in from.iter_mut().step_by(2) {
        slot.write((9, &value));
    }
    let mut to = [const { MaybeUninit::<(u8, &u32)>::uninit() }; 40];
    // SAFETY: two separate arrays of one size.
    unsafe {
        copy(
            to.as_mut_ptr().cast(),
            from.as_ptr().cast(),
            size_of_val(&from),
        )
    };
    for slot in to.iter().step_by(2) {
        // SAFETY: every second element was written before the copy.
        let (byte, pointed) = unsafe { slot.assume_init() };
        assert_eq!((byte, *pointed), (9, 7));
    }
    let from = [const { MaybeUninit::<u8>::uninit() }; 200];
    let mut to = [const { MaybeUninit::<u8>::uninit() }; 200];
    for len in 1..=from.len() {
        // SAFETY: two separate arrays of at least `len` bytes, never read.
        unsafe { copy(to.as_mut_ptr().cast(), from.as_ptr().cast(), len) };
    }
}

#[test]
fn both_symbols_copy_and_return_the_destination() {
    for len in [0, 1, 100, 640] {
        let from = pattern(len);
        for symbol in [memcpy, memmove] {
            let mut held = vec![0_u8; len];
            let to = held.as_mut_ptr().cast();
            // SAFETY: two separate buffers of `len` bytes.
            let returned = unsafe { symbol(to, from.as_ptr().cast(), len) };
            assert_eq!(returned, to);
            assert_eq!(held, from);
        }
    }
}

#[test]
fn an_empty_copy_touches_nothing() {
    // SAFETY: no byte is read or written.
    unsafe { copy(core::ptr::null_mut(), core::ptr::null(), 0) };
}

#[cfg(all(target_os = "linux", not(miri)))]
mod guarded {
    use core::ffi::c_void;

    use super::{copy, lengths, pattern};

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    const PAGE: usize = 4096;
    const INSIDE: usize = 18 * PAGE;

    /// `INSIDE` zeroed bytes between two inaccessible pages.
    struct Fence(*mut u8);

    impl Fence {
        fn new() -> Self {
            // SAFETY: a new private anonymous mapping, whose outer pages are its own.
            unsafe {
                let base = mmap(core::ptr::null_mut(), INSIDE + 2 * PAGE, 3, 0x22, -1, 0);
                assert!(base as isize != -1);
                assert_eq!(mprotect(base, PAGE, 0), 0);
                assert_eq!(mprotect(base.byte_add(INSIDE + PAGE), PAGE, 0), 0);
                Self(base.cast())
            }
        }

        fn inside(&mut self) -> &mut [u8] {
            // SAFETY: the readable pages of the mapping, borrowed as long as the fence.
            unsafe { core::slice::from_raw_parts_mut(self.0.add(PAGE), INSIDE) }
        }
    }

    impl Drop for Fence {
        fn drop(&mut self) {
            // SAFETY: the mapping `new` made, which nothing borrows any more.
            unsafe { munmap(self.0.cast(), INSIDE + 2 * PAGE) };
        }
    }

    #[test]
    fn no_byte_outside_the_ranges_is_touched() {
        let (mut source, mut target) = (Fence::new(), Fence::new());
        for len in lengths() {
            let bytes = pattern(len);
            for from in [0, INSIDE - len] {
                source.inside()[from..from + len].copy_from_slice(&bytes);
                for to in [0, INSIDE - len] {
                    target.inside().fill(0);
                    let (s, t) = (source.inside().as_ptr(), target.inside().as_mut_ptr());
                    // SAFETY: both ranges end inside their fence.
                    unsafe { copy(t.add(to), s.add(from), len) };
                    assert!(
                        target.inside()[to..to + len] == bytes,
                        "len {len} from {from} to {to}"
                    );
                    let written = target.inside().iter().filter(|&&b| b != 0).count();
                    assert_eq!(written, bytes.iter().filter(|&&b| b != 0).count());
                }
            }
        }
    }
}
