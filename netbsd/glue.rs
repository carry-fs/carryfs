// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! The C helpers in `glue.c`. The engine files call the block-cache helpers
//! with the signatures the Linux driver's glue has; `super_block` is a
//! `struct carryfs_mount` here.

use core::ffi::{c_int, c_void};
use kernel::bindings::super_block;

/// A `struct buf` of the device's buffer cache, holding one 4 KiB block.
#[repr(C)]
pub(crate) struct BufferHead {
    _opaque: [u8; 0],
}

/// A data transfer `glue.c` builds for one file request: `struct buf`.
#[repr(C)]
pub(crate) struct Buf {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    pub(crate) fn carryfs_volume(sb: *mut super_block) -> *mut c_void;
    pub(crate) fn carryfs_set_volume(sb: *mut super_block, volume: *mut c_void);

    pub(crate) fn carryfs_bread(sb: *mut super_block, block: u64) -> *mut BufferHead;
    pub(crate) fn carryfs_brelse(bh: *mut BufferHead);
    pub(crate) fn carryfs_bread_cached(sb: *mut super_block, block: u64) -> *mut BufferHead;
    pub(crate) fn carryfs_readahead_blocks(sb: *mut super_block, blocks: *const u64, count: u32);
    pub(crate) fn carryfs_bh_data(bh: *mut BufferHead) -> *const u8;
    pub(crate) fn carryfs_bh_verified(bh: *mut BufferHead) -> bool;
    pub(crate) fn carryfs_bh_set_verified(bh: *mut BufferHead);

    pub(crate) fn carryfs_write_blocks(
        sb: *mut super_block,
        blocks: *const u64,
        pages: *const *const u8,
        count: u32,
    ) -> c_int;
    pub(crate) fn carryfs_flush(sb: *mut super_block) -> c_int;

    /// Read `count` blocks from `block` into `data`, waiting; an errno.
    pub(crate) fn carryfs_read_device(sb: *mut super_block, block: u64, count: u32, data: *mut u8) -> c_int;
    /// Write `count` blocks from `data` at `block`, waiting; an errno.
    pub(crate) fn carryfs_write_device(sb: *mut super_block, block: u64, count: u32, data: *const u8) -> c_int;

    /// The current UTC time: seconds and nanoseconds.
    pub(crate) fn carryfs_now(seconds: *mut i64, nanos: *mut u32);
}
