#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use roomdb_common::{SharedRegion, Word};
use std::sync::atomic::AtomicU64;

/// A `MAP_SHARED` mapping of a file's first bytes. Every process that maps the file
/// sees the same words, and the words are only read and written as atomics.
#[derive(Debug)]
pub struct OsRegion {
    pub(crate) ptr: *mut u8,
    pub(crate) len: usize,
}

// SAFETY: the mapping is shared memory that is only accessed through `AtomicU64`,
// so sending or sharing the handle cannot create a data race within this process.
#[allow(unsafe_code)]
unsafe impl Send for OsRegion {}

// SAFETY: see `Send` above; all access goes through atomics.
#[allow(unsafe_code)]
unsafe impl Sync for OsRegion {}

impl SharedRegion for OsRegion {
    fn len(&self) -> usize {
        self.len
    }

    #[allow(unsafe_code)]
    fn word(&self, offset: usize) -> &dyn Word {
        assert!(
            offset.is_multiple_of(8) && offset < self.len,
            "offset {offset} is misaligned or out of range"
        );
        // SAFETY: the offset is in range and 8-aligned, and `mmap` returns page-aligned
        // memory, so the cast is aligned. The mapping lives as long as `self`.
        unsafe { &*(self.ptr.add(offset).cast::<AtomicU64>()) }
    }
}

#[cfg(unix)]
impl Drop for OsRegion {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` came from one successful `mmap`, unmapped only here.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

#[cfg(windows)]
impl Drop for OsRegion {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        // SAFETY: `ptr` is the base address of the one view from a successful
        // `MapViewOfFile`, unmapped only here. `len` is not needed: the view is unmapped whole.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast(),
            });
        }
    }
}
