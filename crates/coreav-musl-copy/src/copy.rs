use core::arch::x86_64::__m128i;
use core::mem::{MaybeUninit, size_of};

type Block = MaybeUninit<__m128i>;

/// Bytes from which an aligned copy uses string instructions.
#[cfg(not(miri))]
const STRING: usize = 512;

const BLOCK: usize = size_of::<Block>();
const ROUND: usize = 4 * BLOCK;

/// Copies `len` bytes; the two ranges may overlap.
///
/// # Safety
///
/// `from` is valid for reads and `to` for writes of `len` bytes. Neither needs
/// an alignment, and the bytes need not be initialized.
#[inline(always)]
pub(crate) unsafe fn copy(to: *mut u8, from: *const u8, len: usize) {
    // SAFETY: the blocks at 0, 16, `len - 32` and `len - 16` lie inside more than
    // 32 bytes, `ends` gets a type no longer than `len` and `rounds` more than one
    // round.
    unsafe {
        if len > ROUND {
            rounds(to, from, len);
        } else if len > 2 * BLOCK {
            let last = len - 2 * BLOCK;
            let head: [Block; 2] = [load(from), load(from.add(BLOCK))];
            let tail: [Block; 2] = [load(from.add(last)), load(from.add(last + BLOCK))];
            store(to, head[0]);
            store(to.add(BLOCK), head[1]);
            store(to.add(last), tail[0]);
            store(to.add(last + BLOCK), tail[1]);
        } else if len >= BLOCK {
            ends::<__m128i>(to, from, len);
        } else if len >= 8 {
            ends::<u64>(to, from, len);
        } else if len >= 4 {
            ends::<u32>(to, from, len);
        } else if len >= 2 {
            ends::<u16>(to, from, len);
        } else if len == 1 {
            store(to, load::<u8>(from));
        }
    }
}

/// Copies the first and the last `T` of the range, which together cover it when
/// `len` is at most twice their size. Both are read before either is written.
///
/// # Safety
///
/// As `copy`, and `len` is at least the size of `T`.
#[inline(always)]
unsafe fn ends<T>(to: *mut u8, from: *const u8, len: usize) {
    let last = len - size_of::<T>();
    // SAFETY: both accesses lie inside the first `len` bytes.
    unsafe {
        let head = load::<T>(from);
        let tail = load::<T>(from.add(last));
        store(to, head);
        store(to.add(last), tail);
    }
}

/// # Safety
///
/// As `copy`, and `len` is more than `ROUND`.
#[inline(always)]
unsafe fn rounds(to: *mut u8, from: *const u8, len: usize) {
    let last = len - ROUND;
    // SAFETY: a round at `at` covers the bytes from `at` to `at + ROUND`. The first
    // loop stops before `at` reaches `last` and the second while more than a round
    // is left, so every round lies inside the first `len` bytes. Without overlap,
    // or with `to` below `from`, a round written upwards changes only source bytes
    // that were read already; with `to` inside the source the same holds
    // downwards. The round at the far end is read before anything is written.
    unsafe {
        if to.addr().wrapping_sub(from.addr()) >= len {
            #[cfg(not(miri))]
            if len >= STRING
                && from.addr().wrapping_sub(to.addr()) >= len
                && (to.addr() ^ from.addr()) % BLOCK == 0
            {
                return string(to, from, len);
            }
            let tail = load_round(from.add(last));
            let mut at = 0;
            while at < last {
                store_round(to.add(at), load_round(from.add(at)));
                at += ROUND;
            }
            store_round(to.add(last), tail);
        } else {
            let head = load_round(from);
            let mut left = len;
            while left > ROUND {
                left -= ROUND;
                store_round(to.add(left), load_round(from.add(left)));
            }
            store_round(to, head);
        }
    }
}

/// # Safety
///
/// `from` is valid for reads of `ROUND` bytes.
#[inline(always)]
unsafe fn load_round(from: *const u8) -> [Block; 4] {
    // SAFETY: four blocks are one round.
    unsafe {
        [
            load(from),
            load(from.add(BLOCK)),
            load(from.add(2 * BLOCK)),
            load(from.add(3 * BLOCK)),
        ]
    }
}

/// # Safety
///
/// `to` is valid for writes of `ROUND` bytes.
#[inline(always)]
unsafe fn store_round(to: *mut u8, [a, b, c, d]: [Block; 4]) {
    // SAFETY: four blocks are one round.
    unsafe {
        store(to, a);
        store(to.add(BLOCK), b);
        store(to.add(2 * BLOCK), c);
        store(to.add(3 * BLOCK), d);
    }
}

/// # Safety
///
/// As `copy`, and the ranges do not overlap.
#[cfg(not(miri))]
#[inline(always)]
unsafe fn string(to: *mut u8, from: *const u8, len: usize) {
    // SAFETY: the two instructions read and write `len / 8 * 8` and then
    // `len % 8` bytes, upwards because the C ABI keeps the direction flag clear.
    // They change no flag and use no stack.
    unsafe {
        core::arch::asm!(
            "rep movsq",
            "mov ecx, {rest:e}",
            "rep movsb",
            rest = in(reg) len % 8,
            inout("rcx") len / 8 => _,
            inout("rdi") to => _,
            inout("rsi") from => _,
            options(nostack, preserves_flags),
        );
    }
}

/// # Safety
///
/// `from` is valid for reads of the size of `T`.
#[inline(always)]
unsafe fn load<T>(from: *const u8) -> MaybeUninit<T> {
    // SAFETY: any bytes, initialized or not, are a value of `MaybeUninit<T>`.
    unsafe { from.cast::<MaybeUninit<T>>().read_unaligned() }
}

/// # Safety
///
/// `to` is valid for writes of the size of `T`.
#[inline(always)]
unsafe fn store<T>(to: *mut u8, value: MaybeUninit<T>) {
    // SAFETY: the caller's condition; the write needs no alignment.
    unsafe { to.cast::<MaybeUninit<T>>().write_unaligned(value) }
}
