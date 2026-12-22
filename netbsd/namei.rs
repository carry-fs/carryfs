// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Catalog records and namespace changes: create, mkdir, symlink, link,
//! remove, rmdir, rename, and attribute changes (FORMAT.md section 5).
//!
//! Each change edits the open transaction under the volume lock. Checks run
//! before the first edit, so a refused change leaves no trace; an edit that
//! fails part-way faults the volume.

use core::ffi::c_int;

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::commit;
use crate::edit::{Disk, Txn};
use crate::node::Time;
use crate::ondisk::format::{
    extra_links, validate_symlink_target, TreeKind, Validation, INODE_EXTRA_LINKS, INODE_MODE,
    MAINTENANCE_RESERVE, MAX_EXTRA_LINKS, MAX_ID, MODE_RECORDED,
};
use crate::tree::{self, le_u64, Tree};
use crate::volume::{self, State};
use crate::{errno, glue, names, status};

/// The root directory's object ID.
pub(crate) const ROOT: u64 = 1;

/// Kinds of the catalog's inode records.
pub(crate) const FILE: u8 = 1;
pub(crate) const DIRECTORY: u8 = 2;
pub(crate) const SYMLINK: u8 = 3;
/// Inode flag bit 0: the object is unlinked but pinned.
pub(crate) const ORPHAN: u8 = 1;
/// Free blocks a foreground change must leave: the maintenance reserve
/// plus the largest publication.
pub(crate) const HEADROOM: u64 = MAINTENANCE_RESERVE + 4_096;

/// Inode record field offsets.
pub(crate) const PARENT: usize = 8;
pub(crate) const SIZE: usize = 16;
pub(crate) const ALLOCATED: usize = 24;
pub(crate) const CHILDREN: usize = 32;
pub(crate) const CREATED: usize = 40;
pub(crate) const MODIFIED: usize = 56;
pub(crate) const CHANGED: usize = 72;

/// Record `mode`'s nine permission bits in an inode record.
pub(crate) fn set_mode(record: &mut [u8], mode: u32) {
    let field = MODE_RECORDED | (mode & 0o777) as u16;
    record[INODE_MODE..INODE_MODE + 2].copy_from_slice(&field.to_le_bytes());
}

pub(crate) fn set_u64(record: &mut [u8], offset: usize, value: u64) {
    record[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// The current time, clamped to the format's timestamp range.
pub(crate) fn now() -> Time {
    let (mut seconds, mut nanos) = (0, 0);
    // SAFETY: Fills the two locals.
    unsafe { glue::carryfs_now(&mut seconds, &mut nanos) };
    Time {
        seconds: seconds.clamp(-11_644_473_600, 253_402_300_799),
        nanos: nanos.min(999_999_999),
    }
}

pub(crate) fn set_time(record: &mut [u8], offset: usize, time: Time) {
    record[offset..offset + 8].copy_from_slice(&time.seconds.to_le_bytes());
    record[offset + 8..offset + 12].copy_from_slice(&time.nanos.to_le_bytes());
    record[offset + 12..offset + 16].fill(0);
}

/// The key of `object`'s orphan marker in the cleanup tree.
fn orphan_key(object: u64) -> [u8; 9] {
    let mut key = [3; 9];
    key[1..].copy_from_slice(&object.to_be_bytes());
    key
}

/// Lock a writable volume for a change: commit first when the open
/// transaction is large or the workspace short (`commit::make_room`), and
/// open a transaction.
pub(crate) fn begin(sb: *mut super_block) -> Result<volume::Locked<'static>> {
    let volume = volume::of(sb);
    if !volume.writable {
        return Err(EROFS);
    }
    let mut state = volume.lock();
    if state.faulted {
        return Err(EIO);
    }
    commit::make_room(sb, &mut state)?;
    if state.txn.is_none() {
        let txn = Txn::new(&state.root, state.hint)?;
        state.txn = Some(txn);
    }
    Ok(state)
}

/// Run `f` on the open transaction of a writable volume (`begin`).
pub(crate) fn mutate<T>(sb: *mut super_block, f: impl FnOnce(&mut State, &Disk) -> Result<T>) -> Result<T> {
    let mut state = begin(sb)?;
    edit(sb, &mut state, f)
}

/// Run `f` on the open transaction; fault the volume if `f` fails after
/// its first edit.
pub(crate) fn edit<T>(
    sb: *mut super_block,
    state: &mut State,
    f: impl FnOnce(&mut State, &Disk) -> Result<T>,
) -> Result<T> {
    if state.faulted || state.txn.is_none() {
        return Err(EIO);
    }
    let disk = Disk {
        sb,
        uuid: state.root.uuid,
        blocks: state.root.blocks,
        generation: state.root.generation,
    };
    let before = state.txn.as_ref().map_or(0, |txn| txn.edits);
    let result = f(state, &disk);
    if result.is_err() && state.txn.as_ref().map_or(0, |txn| txn.edits) != before {
        pr_err!("a change failed part-way; the volume is read-only until remounted\n");
        volume::fault(sb, state);
    }
    result
}

/// The open transaction; `begin` opened it.
pub(crate) fn txn(state: &mut State) -> &mut Txn {
    state.txn.as_mut().expect("begin opens a transaction")
}

/// `object`'s inode record, as the open transaction sees it.
pub(crate) fn read_record(sb: *mut super_block, state: &State, object: u64) -> Result<KVec<u8>> {
    let key = tree::prefix(object, tree::INODE);
    let mut record = KVec::new();
    Tree::catalog(sb, state)
        .get(&key, |value| tree::append(&mut record, value))?
        .ok_or(ENOENT)?;
    Ok(record)
}

/// Store `object`'s inode record.
pub(crate) fn write_record(state: &mut State, disk: &Disk, object: u64, record: &[u8]) -> Result {
    txn(state).put(disk, TreeKind::Catalog, &tree::prefix(object, tree::INODE), record)
}

/// A directory entry: its target and type.
pub(crate) struct Entry {
    pub(crate) target: u64,
    pub(crate) kind: u8,
}

pub(crate) fn read_entry(sb: *mut super_block, state: &State, key: &[u8]) -> Result<Option<Entry>> {
    Tree::catalog(sb, state).get(key, |value| {
        Ok(Entry {
            target: le_u64(value, 0),
            kind: value.get(8).copied().unwrap_or(0),
        })
    })
}

/// The catalog key of the entry `folded` in directory `parent`.
fn entry_key(parent: u64, folded: &[u8]) -> Result<KVec<u8>> {
    let mut key = KVec::with_capacity(9 + folded.len(), GFP_KERNEL)?;
    key.extend_from_slice(&tree::prefix(parent, tree::ENTRY), GFP_KERNEL)?;
    key.extend_from_slice(folded, GFP_KERNEL)?;
    Ok(key)
}

fn entry_value(target: u64, kind: u8, stored: &[u8]) -> Result<KVec<u8>> {
    let mut value = KVec::with_capacity(12 + stored.len(), GFP_KERNEL)?;
    value.extend_from_slice(&target.to_le_bytes(), GFP_KERNEL)?;
    value.extend_from_slice(&[kind, 0], GFP_KERNEL)?;
    value.extend_from_slice(&(stored.len() as u16).to_le_bytes(), GFP_KERNEL)?;
    value.extend_from_slice(stored, GFP_KERNEL)?;
    Ok(value)
}

/// A component name parsed: stored spelling and comparison key.
fn parse(name: &[u8]) -> Result<(KVec<u8>, KVec<u8>)> {
    let (mut stored, mut folded) = (KVec::new(), KVec::new());
    names::parse(name, &mut stored, &mut folded)?;
    Ok((stored, folded))
}

/// Refuse a change that can grow the catalog when it would eat into the space
/// that removals need.
fn require_headroom(state: &State) -> Result {
    if state.free_blocks() < HEADROOM {
        return Err(ENOSPC);
    }
    Ok(())
}

/// Add `delta` children to directory `dir` and stamp its times.
fn touch_parent(sb: *mut super_block, state: &mut State, disk: &Disk, dir: u64, delta: i64, time: Time) -> Result {
    let mut record = read_record(sb, state, dir)?;
    let children = le_u64(&record, CHILDREN).saturating_add_signed(delta);
    set_u64(&mut record, CHILDREN, children);
    set_time(&mut record, MODIFIED, time);
    set_time(&mut record, CHANGED, time);
    write_record(state, disk, dir, &record)
}

/// Drop one of `object`'s entries, already removed: a file with extra
/// links loses one, and anything else becomes an orphan. Its link count
/// after.
fn drop_link(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64, time: Time) -> Result<u32> {
    let mut record = read_record(sb, state, object)?;
    let links = extra_links(&record);
    if links == 0 {
        orphan(sb, state, disk, object, time)?;
        return Ok(0);
    }
    record[INODE_EXTRA_LINKS..INODE_EXTRA_LINKS + 4].copy_from_slice(&(links - 1).to_le_bytes());
    set_time(&mut record, CHANGED, time);
    write_record(state, disk, object, &record)?;
    Ok(links)
}

/// Mark `object` unlinked: set its orphan flag and add its marker. Its
/// last vnode reference removes it (`carryfs_rust_remove_object`).
fn orphan(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64, time: Time) -> Result {
    let mut record = read_record(sb, state, object)?;
    record[1] |= ORPHAN;
    set_time(&mut record, CHANGED, time);
    write_record(state, disk, object, &record)?;
    txn(state).put(disk, TreeKind::Cleanup, &orphan_key(object), &[])
}

/// # Safety
///
/// `name` and `len` describe a live byte string.
unsafe fn bytes<'a>(name: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: As the caller promises.
    unsafe { core::slice::from_raw_parts(name, len) }
}

/// `VOP_CREATE`, `VOP_MKDIR`, and `VOP_SYMLINK`: make an object of `kind`
/// named `name` in `dir`, with permission bits `mode` or a symlink's
/// `target`; its object ID in `object`.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_create(
    sb: *mut super_block,
    dir: u64,
    name: *const u8,
    len: usize,
    kind: u8,
    mode: u32,
    target: *const u8,
    target_len: usize,
    object: *mut u64,
) -> c_int {
    // SAFETY: glue.c passes the component name and target.
    let (name, target) = unsafe { (bytes(name, len), bytes(target, target_len)) };
    status((|| {
        if kind == SYMLINK {
            validate_symlink_target(target, Validation::Input).map_err(errno)?;
        }
        let (stored, folded) = parse(name)?;
        let key = entry_key(dir, &folded)?;
        let created = mutate(sb, |state, disk| {
            if read_entry(sb, state, &key)?.is_some() {
                return Err(EEXIST);
            }
            require_headroom(state)?;
            let object = txn(state).next_object;
            if object >= MAX_ID - 1 {
                return Err(ENOSPC);
            }
            let time = now();
            let mut record = KVec::with_capacity(128 + target.len(), GFP_KERNEL)?;
            record.resize(128, 0, GFP_KERNEL)?;
            record[0] = kind;
            if kind != SYMLINK {
                set_mode(&mut record, mode);
            }
            set_u64(&mut record, PARENT, dir);
            set_u64(&mut record, SIZE, target.len() as u64);
            set_time(&mut record, CREATED, time);
            set_time(&mut record, MODIFIED, time);
            set_time(&mut record, CHANGED, time);
            record.extend_from_slice(target, GFP_KERNEL)?;
            let value = entry_value(object, kind, &stored)?;
            txn(state).next_object = object + 1;
            write_record(state, disk, object, &record)?;
            txn(state).put(disk, TreeKind::Catalog, &key, &value)?;
            touch_parent(sb, state, disk, dir, 1, time)?;
            Ok(object)
        })?;
        // SAFETY: glue.c passes its result.
        unsafe { *object = created };
        Ok(())
    })())
}

/// `VOP_LINK`: give `object` the entry `name` in `dir`.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_link(
    sb: *mut super_block,
    dir: u64,
    name: *const u8,
    len: usize,
    object: u64,
) -> c_int {
    // SAFETY: glue.c passes the component name.
    let name = unsafe { bytes(name, len) };
    status((|| {
        let (stored, folded) = parse(name)?;
        let key = entry_key(dir, &folded)?;
        mutate(sb, |state, disk| {
            let mut record = read_record(sb, state, object)?;
            if record[0] == DIRECTORY {
                return Err(EPERM);
            }
            if read_entry(sb, state, &key)?.is_some() {
                return Err(EEXIST);
            }
            require_headroom(state)?;
            // An unnamed file gets its first entry; a named one another.
            let relinked = record[1] & ORPHAN != 0;
            let links = extra_links(&record);
            if !relinked {
                if links == MAX_EXTRA_LINKS {
                    return Err(EMLINK);
                }
                record[INODE_EXTRA_LINKS..INODE_EXTRA_LINKS + 4].copy_from_slice(&(links + 1).to_le_bytes());
            }
            let time = now();
            record[1] &= !ORPHAN;
            set_u64(&mut record, PARENT, dir);
            set_time(&mut record, CHANGED, time);
            let value = entry_value(object, record[0], &stored)?;
            write_record(state, disk, object, &record)?;
            txn(state).put(disk, TreeKind::Catalog, &key, &value)?;
            if relinked {
                txn(state).delete(disk, TreeKind::Cleanup, &orphan_key(object))?;
            }
            touch_parent(sb, state, disk, dir, 1, time)
        })
    })())
}

/// `VOP_REMOVE` and `VOP_RMDIR`: remove the entry `name` in `dir`, which
/// must name a directory exactly when `directory` is set; `links` gets its
/// target's link count after.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_remove(
    sb: *mut super_block,
    dir: u64,
    name: *const u8,
    len: usize,
    directory: bool,
    links: *mut u32,
) -> c_int {
    // SAFETY: glue.c passes the component name.
    let name = unsafe { bytes(name, len) };
    status((|| {
        let (_, folded) = parse(name)?;
        let key = entry_key(dir, &folded)?;
        let left = mutate(sb, |state, disk| {
            let entry = read_entry(sb, state, &key)?.ok_or(ENOENT)?;
            match (entry.kind == DIRECTORY, directory) {
                (true, false) => return Err(EISDIR),
                (false, true) => return Err(ENOTDIR),
                _ => {}
            }
            if directory && le_u64(&read_record(sb, state, entry.target)?, CHILDREN) != 0 {
                return Err(ENOTEMPTY);
            }
            let time = now();
            txn(state).delete(disk, TreeKind::Catalog, &key)?;
            touch_parent(sb, state, disk, dir, -1, time)?;
            drop_link(sb, state, disk, entry.target, time)
        })?;
        // SAFETY: glue.c passes its result.
        unsafe { *links = left };
        Ok(())
    })())
}

/// Whether directory `ancestor` is `dir` or holds it, walking up from `dir`.
fn holds(sb: *mut super_block, state: &State, ancestor: u64, mut dir: u64) -> Result<bool> {
    // The linked directory graph is rooted and acyclic; the bound only
    // stops a walk through a corrupt one.
    for _ in 0..1 << 16 {
        if dir == ancestor {
            return Ok(true);
        }
        if dir == ROOT {
            return Ok(false);
        }
        dir = le_u64(&read_record(sb, state, dir)?, PARENT);
    }
    Err(EIO)
}

/// `VOP_RENAME`: move the entry `from_name` in `from` to `to_name` in `to`,
/// replacing an entry there that names a non-directory, or an empty
/// directory when the source is one; `replaced` gets the object that
/// lost that entry, or 0.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn carryfs_rust_rename(
    sb: *mut super_block,
    from: u64,
    from_name: *const u8,
    from_len: usize,
    to: u64,
    to_name: *const u8,
    to_len: usize,
    replaced: *mut u64,
) -> c_int {
    // SAFETY: glue.c passes both component names.
    let (from_name, to_name) = unsafe { (bytes(from_name, from_len), bytes(to_name, to_len)) };
    status((|| {
        let (_, old_folded) = parse(from_name)?;
        let (stored, new_folded) = parse(to_name)?;
        let (old_key, new_key) = (entry_key(from, &old_folded)?, entry_key(to, &new_folded)?);
        let victim = mutate(sb, |state, disk| {
            let source = read_entry(sb, state, &old_key)?.ok_or(ENOENT)?;
            let time = now();
            if old_key == new_key {
                // A case-only rename updates the stored spelling in place.
                let value = entry_value(source.target, source.kind, &stored)?;
                txn(state).put(disk, TreeKind::Catalog, &new_key, &value)?;
                touch_parent(sb, state, disk, from, 0, time)?;
                return Ok(0);
            }
            let destination = read_entry(sb, state, &new_key)?;
            if let Some(destination) = &destination {
                if destination.target == source.target {
                    // Two names of one file: rename(2) changes nothing.
                    return Ok(0);
                }
                match (source.kind == DIRECTORY, destination.kind == DIRECTORY) {
                    (true, false) => return Err(ENOTDIR),
                    (false, true) => return Err(EISDIR),
                    (true, true) => {
                        if le_u64(&read_record(sb, state, destination.target)?, CHILDREN) != 0 {
                            return Err(ENOTEMPTY);
                        }
                    }
                    _ => {}
                }
            }
            if source.kind == DIRECTORY && from != to && holds(sb, state, source.target, to)? {
                return Err(EINVAL);
            }
            require_headroom(state)?;
            let mut moved = read_record(sb, state, source.target)?;
            set_u64(&mut moved, PARENT, to);
            set_time(&mut moved, CHANGED, time);
            let value = entry_value(source.target, source.kind, &stored)?;
            txn(state).delete(disk, TreeKind::Catalog, &old_key)?;
            txn(state).put(disk, TreeKind::Catalog, &new_key, &value)?;
            write_record(state, disk, source.target, &moved)?;
            let victim = match destination {
                Some(destination) => {
                    drop_link(sb, state, disk, destination.target, time)?;
                    touch_parent(sb, state, disk, to, 0, time)?;
                    destination.target
                }
                None => {
                    touch_parent(sb, state, disk, to, 1, time)?;
                    0
                }
            };
            touch_parent(sb, state, disk, from, -1, time)?;
            Ok(victim)
        })?;
        // SAFETY: glue.c passes its result.
        unsafe { *replaced = victim };
        Ok(())
    })())
}

/// Which `carryfs_rust_setattr` fields to change.
const SET_MODE: u32 = 1;
const SET_MODIFIED: u32 = 2;
const SET_CREATED: u32 = 4;

/// `VOP_SETATTR` without a size: change the permission bits and the
/// modification and creation times that `fields` selects, stamping the
/// metadata-change time. A symlink stores no mode.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_setattr(
    sb: *mut super_block,
    object: u64,
    fields: u32,
    mode: u32,
    modified: *const Time,
    created: *const Time,
) -> c_int {
    // SAFETY: glue.c passes both times, set or not.
    let (modified, created) = unsafe { (*modified, *created) };
    status(mutate(sb, |state, disk| {
        let mut record = read_record(sb, state, object)?;
        if fields & SET_MODE != 0 && record[0] != SYMLINK {
            set_mode(&mut record, mode);
        }
        if fields & SET_MODIFIED != 0 {
            set_time(&mut record, MODIFIED, modified);
        }
        if fields & SET_CREATED != 0 {
            set_time(&mut record, CREATED, created);
        }
        set_time(&mut record, CHANGED, now());
        write_record(state, disk, object, &record)
    }))
}

/// Remove an unlinked object's records, retiring its data, in batches.
pub(crate) fn remove_object(sb: *mut super_block, object: u64) -> Result {
    loop {
        let done = mutate(sb, |state, disk| {
            // Data the page cache wrote back for it has nowhere to go.
            state.pending.discard(object);
            let done = crate::write::remove_data_step(sb, state, disk, object)?;
            if done {
                txn(state).delete(disk, TreeKind::Catalog, &tree::prefix(object, tree::INODE))?;
                txn(state).delete(disk, TreeKind::Cleanup, &orphan_key(object))?;
            }
            Ok(done)
        })?;
        if done {
            return Ok(());
        }
    }
}

/// `VOP_INACTIVE` of an object with no links left: remove it.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_remove_object(sb: *mut super_block, object: u64) -> c_int {
    let result = remove_object(sb, object);
    if let Err(error) = result {
        pr_err!("cannot remove object {object}: {:?}\n", error);
    }
    status(result)
}
