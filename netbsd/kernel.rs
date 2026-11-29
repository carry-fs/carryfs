// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! The NetBSD kernel services Rust code needs: the heap and panics.

use core::alloc::{GlobalAlloc, Layout};
use core::ffi::c_void;

unsafe extern "C" {
    fn carryfs_alloc(size: usize) -> *mut c_void;
    fn carryfs_free(ptr: *mut c_void, size: usize);
    fn carryfs_rust_panic(message: *const u8, length: usize) -> !;
}

/// kmem(9) guarantees this alignment; larger alignments over-allocate.
const KMEM_ALIGN: usize = 8;

struct Kmem;

// SAFETY: kmem(9) returns distinct, live blocks of at least the asked size,
// aligned to `KMEM_ALIGN`; larger alignments are handled by padding.
unsafe impl GlobalAlloc for Kmem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() <= KMEM_ALIGN {
            // SAFETY: `size` is nonzero, as `GlobalAlloc` guarantees.
            return unsafe { carryfs_alloc(layout.size()) }.cast();
        }
        core::ptr::null_mut()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `alloc` returned `ptr` for this `layout`.
        unsafe { carryfs_free(ptr.cast(), layout.size()) }
    }
}

#[global_allocator]
static KMEM: Kmem = Kmem;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let message = info.message().as_str().unwrap_or("panic");
    // SAFETY: `message` is a live string slice.
    unsafe { carryfs_rust_panic(message.as_ptr(), message.len()) }
}
