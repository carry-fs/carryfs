// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Native NetBSD driver for CarryFS volumes.
//!
//! The module compiles `ondisk/` by path, sharing encodings, checksums, and
//! filename rules with the userspace `carryfs-ondisk` crate. It also
//! compiles the Linux driver's metadata engine by path: verified B+tree
//! reads (`tree`), copy-on-write edits (`edit`), allocation (`space`),
//! publication (`commit`), and the mount-time check (`check`). Those files
//! use the Linux kernel crate's API; `netbsd/kernel` provides the part they
//! need, and `glue.c` the block I/O behind `glue`. This crate supplies the
//! volume state they lock and everything that faces the NetBSD VFS.

#![no_std]

#[path = "../ondisk/src"]
#[allow(dead_code, unreachable_pub, missing_docs, clippy::all)]
mod ondisk {
    pub mod crc;
    pub mod error;
    pub mod format;
    pub mod name;
    mod name_tables;
}

#[path = "../linux/check.rs"]
mod check;
#[path = "../linux/commit.rs"]
mod commit;
#[path = "../linux/edit.rs"]
mod edit;
#[path = "../linux/space.rs"]
mod space;
#[path = "../linux/tree.rs"]
mod tree;

mod crc;
mod dir;
mod file;
mod glue;
mod namei;
mod names;
mod node;
mod volume;
mod write;

use core::ffi::c_int;
use kernel::prelude::*;

/// Module load: check the shared code before glue.c registers the
/// filesystem.
#[no_mangle]
pub extern "C" fn carryfs_rust_init() -> c_int {
    if !crc::available() {
        pr_err!("this processor lacks the SSE4.2 CRC32C instruction\n");
        return EOPNOTSUPP.to_errno();
    }
    if ondisk::crc::crc32c(b"123456789") != 0xE306_9283 {
        pr_err!("CRC32C does not match the CarryFS reference vector\n");
        return EINVAL.to_errno();
    }
    names::init();
    0
}

/// Module unload, after glue.c unregistered the filesystem.
#[no_mangle]
pub extern "C" fn carryfs_rust_fini() {
    names::fini();
}

/// The kernel error for a failed encoding check. NetBSD has no
/// `EFSCORRUPTED`; corruption is `EIO`, as FFS reports it.
pub(crate) fn errno(error: ondisk::error::Error) -> Error {
    use ondisk::error::Error as E;
    match error {
        E::Corrupt(_) => EIO,
        E::UnsupportedFormat => EOPNOTSUPP,
        E::TooLong(_) => ENAMETOOLONG,
        E::InvalidGeometry | E::InvalidInput(_) | E::InvalidName(_) => EINVAL,
    }
}

/// Log corruption found at `block` and return its error.
pub(crate) fn corrupt(block: u64, error: ondisk::error::Error) -> Error {
    if let ondisk::error::Error::Corrupt(reason) = error {
        pr_err!("corrupt metadata at block {block}: {reason}\n");
    }
    errno(error)
}

/// The result of a C entry point: zero or a positive errno.
pub(crate) fn status(result: Result) -> c_int {
    match result {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}
