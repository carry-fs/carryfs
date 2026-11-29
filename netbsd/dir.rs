// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Directory listing for `VOP_READDIR`.
//!
//! Positions count entries: glue.c emits `.` at 0 and `..` at 1, and the
//! catalog's entries follow from 2 in key order. Each directory vnode keeps
//! a cursor, the position after the last entry listed and that entry's key,
//! so a listing continues without rescanning; another position scans from
//! the first entry.
//!
//! A pass from the first entry also builds a copy of the listing, kept on
//! the vnode once the pass reaches the end with the directory unchanged, as
//! the Linux driver keeps one on its inode. Later listings emit it without
//! the catalog or the volume lock, until glue.c counts a change to the
//! directory.

use core::ffi::{c_int, c_void};

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::ondisk::name::validate_disk_name_characters;
use crate::tree::{self, le_u64, Tree};
use crate::{corrupt, status, volume};

/// Entries read per hold of the volume lock (FORMAT.md section 6's
/// directory page).
const BATCH: usize = 64;

/// Most name bytes a kept listing holds; larger directories are listed
/// from the catalog each time.
const LISTING_BYTES: usize = 2 << 20;

/// A directory's entries in catalog order: names, then their places.
#[derive(Default)]
struct Listing {
    names: KVec<u8>,
    entries: KVec<Kept>,
}

/// One kept entry: its stored name at `at` in the listing's names.
struct Kept {
    at: u32,
    len: u16,
    kind: u8,
    target: u64,
}

impl Listing {
    /// Add an entry after the last; false when the listing would be too large.
    fn add(&mut self, name: &[u8], kind: u8, target: u64) -> Result<bool> {
        if self.names.len() + name.len() > LISTING_BYTES {
            return Ok(false);
        }
        let at = self.names.len() as u32;
        tree::append(&mut self.names, name)?;
        self.entries.push(
            Kept {
                at,
                len: name.len() as u16,
                kind,
                target,
            },
            GFP_KERNEL,
        )?;
        Ok(true)
    }

    fn name(&self, entry: &Kept) -> &[u8] {
        &self.names[entry.at as usize..entry.at as usize + entry.len as usize]
    }
}

/// Where a listing of a directory stopped, and its kept or building copy,
/// each with the directory's change count it belongs to.
#[derive(Default)]
pub(crate) struct Cursor {
    pos: u64,
    key: KVec<u8>,
    building: Option<(Listing, u64)>,
    kept: Option<(Listing, u64)>,
}

/// glue.c's callback that copies one entry out; false once the caller's
/// buffer is full, leaving the entry unlisted.
type Emit = unsafe extern "C" fn(context: *mut c_void, name: *const u8, len: usize, target: u64, kind: u8) -> bool;

/// One entry of a batch, its key then its name at `at` in the batch bytes.
struct Item {
    at: usize,
    key: usize,
    name: usize,
    target: u64,
    kind: u8,
}

/// List `dir` from `*pos` (at least 2), advancing it past each entry
/// emitted; `eof` is set once the last entry is listed. `version` counts
/// the changes to the directory, and `cursor` is the directory vnode's,
/// freed by `carryfs_rust_free_cursor`.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn carryfs_rust_readdir(
    sb: *mut super_block,
    dir: u64,
    version: u64,
    pos: *mut u64,
    cursor: *mut *mut c_void,
    emit: Emit,
    context: *mut c_void,
    eof: *mut bool,
) -> c_int {
    // SAFETY: glue.c passes the vnode's cursor slot, holding the vnode lock.
    let slot = unsafe { &mut *cursor.cast::<*mut Cursor>() };
    let mut kept = if slot.is_null() {
        match KBox::new(Cursor::default(), GFP_KERNEL) {
            Ok(cursor) => cursor,
            Err(error) => return error.to_errno(),
        }
    } else {
        // SAFETY: Made here with `KBox::into_raw`.
        unsafe { KBox::from_raw(*slot) }
    };
    // SAFETY: glue.c passes its position and end flag.
    let (pos, eof) = unsafe { (&mut *pos, &mut *eof) };
    let result = list(sb, dir, version, pos, &mut kept, &mut |name, target, kind| {
        // SAFETY: `emit` copies out of a live slice.
        unsafe { emit(context, name.as_ptr(), name.len(), target, kind) }
    }, eof);
    *slot = KBox::into_raw(kept);
    status(result)
}

/// Free a directory vnode's cursor when glue.c reclaims it.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_free_cursor(cursor: *mut c_void) {
    if !cursor.is_null() {
        // SAFETY: `carryfs_rust_readdir` made it with `KBox::into_raw`.
        drop(unsafe { KBox::from_raw(cursor.cast::<Cursor>()) });
    }
}

fn list(
    sb: *mut super_block,
    dir: u64,
    version: u64,
    pos: &mut u64,
    cursor: &mut Cursor,
    emit: &mut dyn FnMut(&[u8], u64, u8) -> bool,
    eof: &mut bool,
) -> Result {
    match &cursor.kept {
        Some((listing, kept)) if *kept == version => {
            let first = usize::try_from(*pos - 2).unwrap_or(usize::MAX);
            *eof = true;
            for entry in listing.entries.iter().skip(first) {
                if !emit(listing.name(entry), entry.target, entry.kind) {
                    *eof = false;
                    break;
                }
                *pos += 1;
            }
            return Ok(());
        }
        _ => cursor.kept = None,
    }
    let prefix = tree::prefix(dir, tree::ENTRY);
    let resuming = cursor.pos == *pos && !cursor.key.is_empty();
    let mut last = KVec::new();
    let mut skip = 0;
    if resuming {
        tree::append(&mut last, &cursor.key)?;
    } else {
        tree::append(&mut last, &prefix)?;
        skip = pos.saturating_sub(2);
        // Only a pass from the first entry can build a whole listing.
        cursor.building = (*pos == 2).then(|| (Listing::default(), version));
    }
    if cursor.building.as_ref().is_some_and(|(_, built)| *built != version) {
        cursor.building = None;
    }
    let mut after = resuming;
    let volume = volume::of(sb);
    let mut bytes: KVec<u8> = KVec::new();
    let mut items: KVec<Item> = KVec::with_capacity(BATCH, GFP_KERNEL)?;
    loop {
        bytes.clear();
        items.clear();
        let mut ended = false;
        {
            let state = volume.lock();
            let catalog = state.root.catalog.block;
            Tree::catalog(sb, &state).scan(&last, &mut |key, value| {
                if !key.starts_with(&prefix) {
                    ended = true;
                    return Ok(false);
                }
                if after && key == &last[..] {
                    return Ok(true);
                }
                if skip > 0 {
                    skip -= 1;
                    return Ok(true);
                }
                let name = value.get(12..).unwrap_or_default();
                validate_disk_name_characters(name).map_err(|error| corrupt(catalog, error))?;
                let at = bytes.len();
                tree::append(&mut bytes, key)?;
                tree::append(&mut bytes, name)?;
                items.push(
                    Item {
                        at,
                        key: key.len(),
                        name: name.len(),
                        target: le_u64(value, 0),
                        kind: value.get(8).copied().unwrap_or(0),
                    },
                    GFP_KERNEL,
                )?;
                Ok(items.len() < BATCH)
            })?;
            if items.len() < BATCH {
                ended = true;
            }
        }
        let mut emitted = 0usize;
        for item in items.iter() {
            let name = &bytes[item.at + item.key..item.at + item.key + item.name];
            if !emit(name, item.target, item.kind) {
                break;
            }
            *pos += 1;
            emitted += 1;
            if let Some((listing, _)) = &mut cursor.building {
                if !listing.add(name, item.kind, item.target)? {
                    cursor.building = None;
                }
            }
        }
        if let Some(item) = emitted.checked_sub(1).map(|index| &items[index]) {
            last.clear();
            tree::append(&mut last, &bytes[item.at..item.at + item.key])?;
            after = true;
        }
        if emitted < items.len() {
            *eof = false;
            break;
        }
        if ended {
            *eof = true;
            // Every entry is in the listing, and the directory is as it was.
            cursor.kept = cursor.building.take();
            break;
        }
    }
    cursor.pos = *pos;
    cursor.key = last;
    Ok(())
}
