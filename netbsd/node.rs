// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Objects as vnodes see them: attributes, name lookup, and symlink
//! targets. glue.c owns the vnodes and caches what `Attr` reports.

use core::ffi::c_int;

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::namei::{self, DIRECTORY, FILE, SYMLINK};
use crate::ondisk::format::{extra_links, ATTRIBUTE_HIDDEN, INODE_ATTRIBUTES, INODE_MODE};
use crate::tree::le_u64;
use crate::volume::{self, State};
use crate::{corrupt, names, status};

/// Inode flag bit 0: the object is unlinked but pinned.
const ORPHAN: u8 = 1;

/// A timestamp: signed Unix seconds and nanoseconds.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Time {
    pub(crate) seconds: i64,
    pub(crate) nanos: u32,
}

/// An object's attributes, for `struct vattr`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Attr {
    pub(crate) parent: u64,
    pub(crate) size: u64,
    /// 4 KiB blocks the object's extents own.
    pub(crate) allocated: u64,
    pub(crate) created: Time,
    pub(crate) modified: Time,
    pub(crate) changed: Time,
    pub(crate) links: u32,
    /// Permission bits.
    pub(crate) mode: u16,
    pub(crate) kind: u8,
    pub(crate) hidden: u8,
}

fn time(record: &[u8], offset: usize) -> Time {
    Time {
        seconds: le_u64(record, offset) as i64,
        nanos: le_u64(record, offset + 8) as u32,
    }
}

/// Decode an inode record, which `decode_page` validated: its type,
/// length, flags, mode, and timestamp ranges.
pub(crate) fn decode(record: &[u8]) -> Attr {
    let kind = record.first().copied().unwrap_or(0);
    // A zero mode field means the type's default; a symlink has none.
    let stored = u16::from_le_bytes([record[INODE_MODE], record[INODE_MODE + 1]]);
    let mode = match kind {
        SYMLINK => 0o777,
        _ if stored != 0 => stored & 0o777,
        DIRECTORY => 0o755,
        _ => 0o644,
    };
    let orphan = record[1] & ORPHAN != 0;
    Attr {
        parent: le_u64(record, 8),
        size: le_u64(record, 16),
        allocated: le_u64(record, 24),
        created: time(record, 40),
        modified: time(record, 56),
        changed: time(record, 72),
        links: if orphan { 0 } else { extra_links(record) + 1 },
        mode,
        kind,
        hidden: u8::from(record[INODE_ATTRIBUTES] & ATTRIBUTE_HIDDEN != 0),
    }
}

/// `object`'s attributes; a missing record is corruption, since a vnode or
/// directory entry names it.
pub(crate) fn attributes(sb: *mut super_block, state: &State, object: u64) -> Result<Attr> {
    let record = namei::read_record(sb, state, object).map_err(|error| {
        if error == ENOENT {
            corrupt(
                state.root.catalog.block,
                crate::ondisk::error::Error::Corrupt("missing inode record"),
            )
        } else {
            error
        }
    })?;
    let attr = decode(&record);
    if !matches!(attr.kind, FILE | DIRECTORY | SYMLINK) {
        return Err(corrupt(object, crate::ondisk::error::Error::Corrupt("invalid inode type")));
    }
    Ok(attr)
}

/// `VFS_LOADVNODE` and `VOP_GETATTR`: `object`'s attributes.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_getattr(sb: *mut super_block, object: u64, attr: *mut Attr) -> c_int {
    status(attributes(sb, &volume::of(sb).lock(), object).map(|found| {
        // SAFETY: glue.c passes its `Attr` to fill.
        unsafe { *attr = found };
    }))
}

/// `VOP_LOOKUP`: the object `name` names in `dir`, and whether the entry
/// is spelled exactly so rather than as another spelling with the same
/// comparison key; `ENOENT` when none.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_lookup(
    sb: *mut super_block,
    dir: u64,
    name: *const u8,
    len: usize,
    object: *mut u64,
    exact: *mut bool,
) -> c_int {
    // SAFETY: glue.c passes the component name's bytes.
    let name = unsafe { core::slice::from_raw_parts(name, len) };
    status((|| {
        let key = names::entry_key(dir, name)?.ok_or(ENOENT)?;
        let state = volume::of(sb).lock();
        let found = crate::tree::Tree::catalog(sb, &state).get(&key, |value| {
            Ok((le_u64(value, 0), value.get(12..) == Some(name)))
        })?;
        let (target, spelled) = found.ok_or(ENOENT)?;
        // SAFETY: glue.c passes its results.
        unsafe {
            *object = target;
            *exact = spelled;
        }
        Ok(())
    })())
}

/// `VOP_READLINK`: copy up to `capacity` bytes of `object`'s target to
/// `buffer`, setting `len` to its length.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_readlink(
    sb: *mut super_block,
    object: u64,
    buffer: *mut u8,
    capacity: usize,
    len: *mut usize,
) -> c_int {
    status((|| {
        let record = namei::read_record(sb, &volume::of(sb).lock(), object)?;
        if record.first() != Some(&SYMLINK) {
            return Err(EINVAL);
        }
        let target = record.get(128..).unwrap_or_default();
        let take = target.len().min(capacity);
        // SAFETY: glue.c passes a buffer of `capacity` bytes and its result.
        unsafe {
            core::ptr::copy_nonoverlapping(target.as_ptr(), buffer, take);
            *len = take;
        }
        Ok(())
    })())
}
