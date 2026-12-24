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
const SAMPLES: usize = PAGE / size_of::<u16>();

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
    pub(crate) fn hold(&mut self, values: &[u16], against_start: bool) -> &mut [u16] {
        assert!(values.len() <= SAMPLES);
        let start = if against_start {
            0
        } else {
            SAMPLES - values.len()
        };
        let held = unsafe {
            let page = self.0.add(PAGE).cast::<u16>();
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
