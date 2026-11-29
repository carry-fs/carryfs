// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Native NetBSD driver for CarryFS volumes.
//!
//! The module compiles `ondisk/` by path, sharing encodings, checksums, and
//! filename rules with the userspace `carryfs-ondisk` crate.

#![no_std]

extern crate alloc;

#[path = "../ondisk/src"]
#[allow(dead_code, unreachable_pub, missing_docs, clippy::all)]
mod ondisk {
    pub mod crc;
    pub mod error;
    pub mod format;
    pub mod name;
    mod name_tables;
}

mod kernel;

use core::ffi::c_int;

/// Module load: check the shared code before registering the filesystem.
#[no_mangle]
pub extern "C" fn carryfs_rust_init() -> c_int {
    if ondisk::crc::crc32c(b"123456789") != 0xE306_9283 {
        return 22; // EINVAL
    }
    let mut probe = alloc::vec::Vec::new();
    if probe.try_reserve(4096).is_err() {
        return 12; // ENOMEM
    }
    probe.push(1u8);
    0
}
