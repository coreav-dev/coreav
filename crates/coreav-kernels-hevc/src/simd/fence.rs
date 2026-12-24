use core::ffi::c_void;

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

const READ_WRITE: i32 = 3;
const PRIVATE_ANONYMOUS: i32 = 0x22;
const PAGE: usize = 4096;

/// Integers, for which any bytes are a value.
pub(crate) trait Word: Copy {}
impl Word for u8 {}
impl Word for i16 {}
impl Word for i32 {}
impl Word for u16 {}

/// One page of samples between two inaccessible pages.
pub(crate) struct Fence(*mut u8);

impl Fence {
    pub(crate) fn new() -> Self {
        unsafe {
            let base = mmap(
                core::ptr::null_mut(),
                3 * PAGE,
                READ_WRITE,
                PRIVATE_ANONYMOUS,
                -1,
                0,
            );
            assert!(base as isize != -1);
            let base = base.cast::<u8>();
            assert_eq!(mprotect(base.cast(), PAGE, 0), 0);
            assert_eq!(mprotect(base.add(2 * PAGE).cast(), PAGE, 0), 0);
            Fence(base)
        }
    }

    /// Copies `values` against the page before them, or against the page after them.
    pub(crate) fn hold<T: Word>(&mut self, values: &[T], against_start: bool) -> &mut [T] {
        let capacity = PAGE / size_of::<T>();
        assert!(values.len() <= capacity);
        let start = if against_start {
            0
        } else {
            capacity - values.len()
        };
        let held = unsafe {
            let page = self.0.add(PAGE).cast::<T>();
            core::slice::from_raw_parts_mut(page.add(start), values.len())
        };
        held.copy_from_slice(values);
        held
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        unsafe { munmap(self.0.cast(), 3 * PAGE) };
    }
}
