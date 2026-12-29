use core::ffi::c_void;

use crate::copy::copy;

#[cfg_attr(not(test), unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn memcpy(
    to: *mut c_void,
    from: *const c_void,
    len: usize,
) -> *mut c_void {
    // SAFETY: C's contract for `memcpy` is stricter than `copy`'s.
    unsafe { copy(to.cast(), from.cast(), len) };
    to
}

#[cfg_attr(not(test), unsafe(no_mangle))]
pub(crate) unsafe extern "C" fn memmove(
    to: *mut c_void,
    from: *const c_void,
    len: usize,
) -> *mut c_void {
    // SAFETY: C's contract for `memmove` is `copy`'s.
    unsafe { copy(to.cast(), from.cast(), len) };
    to
}
