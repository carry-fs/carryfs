// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! The part of the Linux kernel crate's API that the shared engine files
//! (`linux/{tree,edit,space,commit,check}.rs`) use, over NetBSD kernel
//! services from `glue.c`: the heap, errors, logging, and a sleepable lock.
//! Allocation sleeps until it succeeds (`KM_SLEEP`), so the fallible
//! signatures never fail for lack of memory.

#![no_std]

extern crate alloc;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::fmt;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};

unsafe extern "C" {
    fn carryfs_alloc(size: usize) -> *mut c_void;
    fn carryfs_free(ptr: *mut c_void, size: usize);
    fn carryfs_rust_panic(message: *const u8, length: usize) -> !;
    fn carryfs_log(level: i32, message: *const u8, length: usize);
    fn carryfs_lock_new() -> *mut c_void;
    fn carryfs_lock_free(lock: *mut c_void);
    fn carryfs_lock_enter(lock: *mut c_void);
    fn carryfs_lock_exit(lock: *mut c_void);
}

/// kmem(9) aligns allocations to this; no kernel type here needs more.
const KMEM_ALIGN: usize = 8;

struct Kmem;

// SAFETY: kmem(9) returns distinct live blocks of at least the asked size,
// aligned to `KMEM_ALIGN`; larger alignments fail the allocation.
unsafe impl GlobalAlloc for Kmem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > KMEM_ALIGN {
            return core::ptr::null_mut();
        }
        // SAFETY: `GlobalAlloc` guarantees a nonzero size.
        unsafe { carryfs_alloc(layout.size()) }.cast()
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
    let mut line = Line::new();
    let _ = fmt::write(&mut line, format_args!("{}", info.message()));
    if let Some(location) = info.location() {
        let _ = fmt::write(&mut line, format_args!(" at {}:{}", location.file(), location.line()));
    }
    let text = line.text();
    // SAFETY: `text` is a live byte slice.
    unsafe { carryfs_rust_panic(text.as_ptr(), text.len()) }
}

pub mod error {
    //! NetBSD errno values, positive as the kernel returns them.

    /// A kernel error: a positive NetBSD errno.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Error(i32);

    impl Error {
        pub const fn from_errno(errno: i32) -> Self {
            Self(if errno < 0 { -errno } else { errno })
        }

        /// The positive errno a vnode or VFS operation returns.
        pub const fn to_errno(self) -> i32 {
            self.0
        }
    }

    pub type Result<T = (), E = Error> = core::result::Result<T, E>;

    pub mod code {
        use super::Error;

        pub const EPERM: Error = Error(1);
        pub const ENOENT: Error = Error(2);
        pub const EIO: Error = Error(5);
        pub const ENXIO: Error = Error(6);
        pub const E2BIG: Error = Error(7);
        pub const EBADF: Error = Error(9);
        pub const ENOMEM: Error = Error(12);
        pub const EACCES: Error = Error(13);
        pub const EBUSY: Error = Error(16);
        pub const EEXIST: Error = Error(17);
        pub const EXDEV: Error = Error(18);
        pub const ENOTDIR: Error = Error(20);
        pub const EISDIR: Error = Error(21);
        pub const EINVAL: Error = Error(22);
        pub const EFBIG: Error = Error(27);
        pub const ENOSPC: Error = Error(28);
        pub const EROFS: Error = Error(30);
        pub const EMLINK: Error = Error(31);
        pub const ERANGE: Error = Error(34);
        pub const EOPNOTSUPP: Error = Error(45);
        pub const ENAMETOOLONG: Error = Error(63);
        pub const ENOTEMPTY: Error = Error(66);
        pub const EFTYPE: Error = Error(79);
    }
}

pub mod alloc_flags {
    /// Allocation flags; every allocation here may sleep.
    #[derive(Clone, Copy)]
    pub struct Flags;

    pub const GFP_KERNEL: Flags = Flags;
}

use alloc_flags::Flags;
use error::{code::ENOMEM, Result};

/// A vector whose growth reports failure, like the Linux kernel's `KVec`.
pub struct KVec<T>(alloc::vec::Vec<T>);

/// Linux's vector that falls back to `vmalloc`, which `kmem_alloc` does here.
pub type KVVec<T> = KVec<T>;

impl<T> KVec<T> {
    pub const fn new() -> Self {
        Self(alloc::vec::Vec::new())
    }

    pub fn with_capacity(capacity: usize, _flags: Flags) -> Result<Self> {
        let mut vec = alloc::vec::Vec::new();
        vec.try_reserve_exact(capacity).map_err(|_| ENOMEM)?;
        Ok(Self(vec))
    }

    pub fn reserve(&mut self, additional: usize, _flags: Flags) -> Result {
        self.0.try_reserve(additional).map_err(|_| ENOMEM)
    }

    pub fn push(&mut self, value: T, flags: Flags) -> Result {
        self.reserve(1, flags)?;
        self.0.push(value);
        Ok(())
    }

    /// Push without growing; the value back when there is no room.
    pub fn push_within_capacity(&mut self, value: T) -> core::result::Result<(), T> {
        if self.0.len() == self.0.capacity() {
            return Err(value);
        }
        self.0.push(value);
        Ok(())
    }

    pub fn insert(&mut self, index: usize, value: T, flags: Flags) -> Result {
        self.reserve(1, flags)?;
        self.0.insert(index, value);
        Ok(())
    }

    pub fn remove(&mut self, index: usize) -> T {
        self.0.remove(index)
    }

    pub fn pop(&mut self) -> Option<T> {
        self.0.pop()
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    pub fn truncate(&mut self, len: usize) {
        self.0.truncate(len)
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.0.retain(keep)
    }

    pub fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<T>] {
        self.0.spare_capacity_mut()
    }

    /// # Safety
    ///
    /// The `additional` elements after the current length are initialized.
    pub unsafe fn inc_len(&mut self, additional: usize) {
        let len = self.0.len() + additional;
        // SAFETY: The caller initialized them, within capacity.
        unsafe { self.0.set_len(len) }
    }
}

impl<T: Clone> KVec<T> {
    pub fn extend_from_slice(&mut self, other: &[T], flags: Flags) -> Result {
        self.reserve(other.len(), flags)?;
        self.0.extend_from_slice(other);
        Ok(())
    }

    pub fn resize(&mut self, len: usize, value: T, flags: Flags) -> Result {
        self.reserve(len.saturating_sub(self.0.len()), flags)?;
        self.0.resize(len, value);
        Ok(())
    }
}

impl<T: PartialEq> PartialEq for KVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T> Default for KVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Deref for KVec<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T> DerefMut for KVec<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<'a, T> IntoIterator for &'a KVec<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T> IntoIterator for KVec<T> {
    type Item = T;
    type IntoIter = alloc::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// A heap allocation whose creation reports failure, like `KBox`.
pub struct KBox<T: ?Sized>(alloc::boxed::Box<T>);

impl<T> KBox<T> {
    pub fn new(value: T, _flags: Flags) -> Result<Self> {
        Ok(Self(alloc::boxed::Box::new(value)))
    }
}

impl<T: ?Sized> KBox<T> {
    pub fn into_raw(this: Self) -> *mut T {
        alloc::boxed::Box::into_raw(this.0)
    }

    /// # Safety
    ///
    /// `raw` came from `into_raw` and is not used again.
    pub unsafe fn from_raw(raw: *mut T) -> Self {
        // SAFETY: As the caller promises.
        Self(unsafe { alloc::boxed::Box::from_raw(raw) })
    }
}

impl<T: ?Sized> Deref for KBox<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized> DerefMut for KBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// One log line, cut at its buffer's end.
pub struct Line {
    buffer: [u8; 256],
    len: usize,
}

impl Line {
    pub const fn new() -> Self {
        Self {
            buffer: [0; 256],
            len: 0,
        }
    }

    pub fn text(&self) -> &[u8] {
        &self.buffer[..self.len]
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let take = text.len().min(self.buffer.len() - self.len);
        self.buffer[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

#[doc(hidden)]
pub fn log(level: i32, args: fmt::Arguments<'_>) {
    let mut line = Line::new();
    let _ = fmt::write(&mut line, args);
    let text = line.text();
    // SAFETY: `text` is a live byte slice.
    unsafe { carryfs_log(level, text.as_ptr(), text.len()) }
}

/// Log an error, prefixed with the driver name; formats like `format!`.
#[macro_export]
macro_rules! pr_err {
    ($($arg:tt)*) => { $crate::log(0, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! pr_warn {
    ($($arg:tt)*) => { $crate::log(1, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! pr_info {
    ($($arg:tt)*) => { $crate::log(2, format_args!($($arg)*)) };
}

pub mod sync {
    //! A lock that may be held across I/O: rwlock(9) taken as a writer,
    //! which, unlike an adaptive mutex, a thread may sleep holding.

    use super::*;

    pub struct Mutex<T> {
        lock: *mut c_void,
        data: UnsafeCell<T>,
    }

    // SAFETY: The rwlock serializes all access to `data`.
    unsafe impl<T: Send> Sync for Mutex<T> {}
    // SAFETY: As above; the lock itself may be used from any thread.
    unsafe impl<T: Send> Send for Mutex<T> {}

    impl<T> Mutex<T> {
        pub fn new(data: T) -> Self {
            // SAFETY: Allocates and initializes a new rwlock.
            let lock = unsafe { carryfs_lock_new() };
            Self {
                lock,
                data: UnsafeCell::new(data),
            }
        }

        pub fn lock(&self) -> MutexGuard<'_, T> {
            // SAFETY: `lock` is live until `drop`.
            unsafe { carryfs_lock_enter(self.lock) };
            MutexGuard { mutex: self }
        }

        /// The data, without locking: the caller has exclusive access.
        pub fn get_mut(&mut self) -> &mut T {
            self.data.get_mut()
        }
    }

    impl<T> Drop for Mutex<T> {
        fn drop(&mut self) {
            // SAFETY: No guard outlives the mutex.
            unsafe { carryfs_lock_free(self.lock) };
        }
    }

    pub struct MutexGuard<'a, T> {
        mutex: &'a Mutex<T>,
    }

    impl<T> Deref for MutexGuard<'_, T> {
        type Target = T;

        fn deref(&self) -> &T {
            // SAFETY: The guard holds the lock.
            unsafe { &*self.mutex.data.get() }
        }
    }

    impl<T> DerefMut for MutexGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: The guard holds the lock.
            unsafe { &mut *self.mutex.data.get() }
        }
    }

    impl<T> Drop for MutexGuard<'_, T> {
        fn drop(&mut self) {
            // SAFETY: Taken in `lock`.
            unsafe { carryfs_lock_exit(self.mutex.lock) };
        }
    }
}

pub mod bindings {
    //! The mount that engine functions pass to `glue.c`: a
    //! `struct carryfs_mount`, opaque here.

    #[allow(non_camel_case_types)]
    #[repr(C)]
    pub struct super_block {
        _opaque: [u8; 0],
    }
}

pub mod prelude {
    pub use crate::alloc_flags::GFP_KERNEL;
    pub use crate::error::code::*;
    pub use crate::error::{Error, Result};
    pub use crate::{pr_err, pr_info, pr_warn, KBox, KVVec, KVec};
}
