// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! File data writes and size changes (FORMAT.md section 5, "Read, write,
//! and truncate rules").
//!
//! genfs's putpages hands `VOP_STRATEGY` dirty ranges of a file. Each
//! touched 64 KiB unit is rewritten whole to new blocks: the new bytes over
//! the old unit, read and verified, or zeros. The units are written and
//! checksummed, then their extents and checksums replace the old ones in
//! the open transaction, retiring the old blocks. The volume lock is held
//! throughout, so no commit sees blocks allocated but unowned.

use core::ffi::c_int;

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::edit::Disk;
use crate::file::{carryfs_write_runs, read_unit, unit_blocks, unit_valid, Run, UNIT_BLOCKS};
use crate::namei::{begin, edit, now, read_record, set_time, set_u64, txn, write_record, ALLOCATED, CHANGED, MODIFIED, SIZE};
use crate::node::Time;
use crate::ondisk::crc::{DataUnitCrc, UNIT_BYTES};
use crate::ondisk::format::{
    checksum_slot, compact_group, set_checksum_slot, TreeKind, BLOCK_BYTES, CHECKSUM_GROUP_BYTES,
    EXTENT_UNWRITTEN, MAINTENANCE_RESERVE,
};
use crate::tree::{self, be_u64, le_u64, Tree};
use crate::volume::{Locked, State};
use crate::{commit, errno, status};

unsafe extern "C" {
    /// Drop cached metadata copies of `count` blocks from `block`, which
    /// now hold data.
    fn carryfs_forget_blocks(sb: *mut super_block, block: u64, count: u64);
}

/// An extent: logical start, physical start, count, and whether unwritten.
type ExtentRun = (u64, u64, u64, bool);

fn extent_run(key: &[u8], value: &[u8]) -> ExtentRun {
    (
        be_u64(key, 9),
        le_u64(value, 0),
        le_u64(value, 8) & u64::from(u32::MAX),
        le_u64(value, 8) >> 32 != 0,
    )
}

/// The last extent of `object` starting at or before logical block `at`.
fn extent_floor(sb: *mut super_block, state: &State, object: u64, at: u64) -> Result<Option<ExtentRun>> {
    let prefix = tree::prefix(object, tree::EXTENT);
    Ok(Tree::catalog(sb, state)
        .floor(&tree::numbered_key(object, tree::EXTENT, at), |key, value| {
            Ok(key.starts_with(&prefix).then(|| extent_run(key, value)))
        })?
        .flatten())
}

/// The extents of `object` overlapping logical blocks `[start, end)`, whole,
/// and the last extent starting at or before `start`, overlapping or not.
fn read_extents(
    sb: *mut super_block,
    state: &State,
    object: u64,
    start: u64,
    end: u64,
) -> Result<(Option<ExtentRun>, KVec<ExtentRun>)> {
    let prefix = tree::prefix(object, tree::EXTENT);
    let mut found: KVec<ExtentRun> = KVec::new();
    let floor = extent_floor(sb, state, object, start)?;
    if let Some(run) = floor.filter(|(logical, _, count, _)| logical + count > start) {
        found.push(run, GFP_KERNEL)?;
    }
    Tree::catalog(sb, state).scan(&tree::numbered_key(object, tree::EXTENT, start + 1), &mut |key, value| {
        if !key.starts_with(&prefix) || be_u64(key, 9) >= end {
            return Ok(false);
        }
        found.push(extent_run(key, value), GFP_KERNEL)?;
        Ok(true)
    })?;
    Ok((floor, found))
}

/// Remove `object`'s extents within logical blocks `start..end`, keeping
/// the parts outside and retiring the blocks inside; the blocks removed.
fn remove_extents(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64, start: u64, end: u64) -> Result<u64> {
    let (_, found) = read_extents(sb, state, object, start, end)?;
    remove_found(state, disk, object, start, end, &found)
}

/// `remove_extents` of `found`, the extents `read_extents` found.
fn remove_found(state: &mut State, disk: &Disk, object: u64, start: u64, end: u64, found: &[ExtentRun]) -> Result<u64> {
    let mut removed = 0;
    for (logical, physical, count, unwritten) in found.iter().copied() {
        let overlap_start = logical.max(start);
        let overlap_end = (logical + count).min(end);
        if overlap_start >= overlap_end {
            continue;
        }
        txn(state).delete(disk, TreeKind::Catalog, &tree::numbered_key(object, tree::EXTENT, logical))?;
        txn(state).retire(disk, physical + overlap_start - logical, overlap_end - overlap_start)?;
        removed += overlap_end - overlap_start;
        if logical < start {
            put_raw_extent(state, disk, object, logical, physical, start - logical, unwritten)?;
        }
        if logical + count > end {
            put_raw_extent(state, disk, object, end, physical + (end - logical), logical + count - end, unwritten)?;
        }
    }
    Ok(removed)
}

fn put_raw_extent(
    state: &mut State,
    disk: &Disk,
    object: u64,
    logical: u64,
    physical: u64,
    count: u64,
    unwritten: bool,
) -> Result {
    let mut value = [0u8; 16];
    value[..8].copy_from_slice(&physical.to_le_bytes());
    value[8..12].copy_from_slice(&(count as u32).to_le_bytes());
    value[12..16].copy_from_slice(&(if unwritten { EXTENT_UNWRITTEN } else { 0 }).to_le_bytes());
    txn(state).put(disk, TreeKind::Catalog, &tree::numbered_key(object, tree::EXTENT, logical), &value)
}

/// Map `count` blocks from `physical` at `logical`, extending `before`, the
/// catalog's last extent at or before `logical`, when they continue it.
/// Returns the extent that maps them.
fn put_after(
    state: &mut State,
    disk: &Disk,
    object: u64,
    before: Option<ExtentRun>,
    logical: u64,
    physical: u64,
    count: u64,
) -> Result<ExtentRun> {
    if let Some((start, first, length, false)) = before {
        if start + length == logical && first + length == physical && length + count <= u64::from(u32::MAX) {
            put_raw_extent(state, disk, object, start, first, length + count, false)?;
            return Ok((start, first, length + count, false));
        }
    }
    put_raw_extent(state, disk, object, logical, physical, count, false)?;
    Ok((logical, physical, count, false))
}

/// Set or clear the checksum slot of `unit`.
fn set_checksum(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64, unit: u64, crc: Option<u32>) -> Result {
    let key = tree::numbered_key(object, tree::CHECKSUMS, unit / 256);
    let mut group = KBox::new([0u8; CHECKSUM_GROUP_BYTES], GFP_KERNEL)?;
    Tree::catalog(sb, state).get(&key, |value| {
        let len = value.len().min(CHECKSUM_GROUP_BYTES);
        group[..len].copy_from_slice(&value[..len]);
        Ok(())
    })?;
    set_checksum_slot(&mut group, (unit % 256) as usize, crc);
    let stored = compact_group(&group);
    if stored.len() > 32 {
        txn(state).put(disk, TreeKind::Catalog, &key, stored)
    } else {
        txn(state).delete(disk, TreeKind::Catalog, &key).map(drop)
    }
}

/// Clear the checksum slots of units `first..end`, dropping emptied groups.
fn clear_checksums(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64, first: u64, end: u64) -> Result {
    let prefix = tree::prefix(object, tree::CHECKSUMS);
    let mut groups: KVec<u64> = KVec::new();
    Tree::catalog(sb, state).scan(&tree::numbered_key(object, tree::CHECKSUMS, first / 256), &mut |key, _| {
        let group = be_u64(key, 9);
        if !key.starts_with(&prefix) || group * 256 >= end {
            return Ok(false);
        }
        groups.push(group, GFP_KERNEL)?;
        Ok(true)
    })?;
    for group in groups.iter().copied() {
        let key = tree::numbered_key(object, tree::CHECKSUMS, group);
        let mut full = KBox::new([0u8; CHECKSUM_GROUP_BYTES], GFP_KERNEL)?;
        Tree::catalog(sb, state).get(&key, |value| {
            let len = value.len().min(CHECKSUM_GROUP_BYTES);
            full[..len].copy_from_slice(&value[..len]);
            Ok(())
        })?;
        let low = first.max(group * 256) - group * 256;
        let high = end.min((group + 1) * 256) - group * 256;
        for slot in low..high {
            if checksum_slot(&full[..], slot as usize).ok().flatten().is_some() {
                set_checksum_slot(&mut full, slot as usize, None);
            }
        }
        let stored = compact_group(&full);
        if stored.len() > 32 {
            txn(state).put(disk, TreeKind::Catalog, &key, stored)?;
        } else {
            txn(state).delete(disk, TreeKind::Catalog, &key)?;
        }
    }
    Ok(())
}

/// Blocks of `object` that extents map within logical blocks `[first, end)`.
fn mapped(sb: *mut super_block, state: &State, object: u64, first: u64, end: u64) -> Result<u64> {
    let (_, found) = read_extents(sb, state, object, first, end)?;
    Ok(found
        .iter()
        .map(|(logical, _, count, _)| (logical + count).min(end).saturating_sub((*logical).max(first)))
        .sum())
}

/// Units to write: each one's index and its 64 KiB of new content.
pub(crate) struct Units {
    indices: KVec<u64>,
    data: KVec<u8>,
}

impl Units {
    fn new() -> Self {
        Self {
            indices: KVec::new(),
            data: KVec::new(),
        }
    }

    /// Add unit `index`, after the last, filled with its stored content
    /// for a file whose stored size is `stored`; its 64 KiB.
    fn add(&mut self, sb: *mut super_block, state: &State, object: u64, stored: u64, index: u64, read: bool) -> Result<&mut [u8]> {
        self.indices.push(index, GFP_KERNEL)?;
        let at = self.data.len();
        self.data.resize(at + UNIT_BYTES, 0, GFP_KERNEL)?;
        let unit = &mut self.data[at..];
        if read && index * (UNIT_BYTES as u64) < stored {
            read_unit(sb, state, object, stored, index, unit)?;
        }
        Ok(unit)
    }
}

/// Write `units` as the content of `object` for a file of `size` bytes,
/// replacing their extents and checksums and recording `size` and the
/// times; the blocks the file then has. The caller holds the volume lock
/// with a transaction open.
fn write_units(
    sb: *mut super_block,
    state: &mut Locked<'_>,
    object: u64,
    units: &mut Units,
    size: u64,
    times: (Time, Time),
) -> Result<u64> {
    // Zero each unit past its valid bytes: a block's tail past EOF must be.
    for (position, index) in units.indices.iter().copied().enumerate() {
        let valid = unit_valid(size, index);
        units.data[position * UNIT_BYTES + valid..(position + 1) * UNIT_BYTES].fill(0);
    }
    // Replacing writes may borrow from the reserve up to the blocks they
    // retire (FORMAT.md section 6, "Work budgets").
    let mut needed = 0;
    let mut credit = 0;
    for index in units.indices.iter().copied() {
        needed += unit_blocks(size, index);
        credit += mapped(sb, state, object, index * UNIT_BLOCKS, (index + 1) * UNIT_BLOCKS)?;
    }
    let enough = |state: &State| state.free_blocks() >= needed + MAINTENANCE_RESERVE.saturating_sub(credit.min(needed));
    if !enough(state) && state.reclaim_pending {
        // Retired blocks of earlier commits come back once one publishes.
        commit::commit(sb, state)?;
        if state.txn.is_none() {
            state.txn = Some(crate::edit::Txn::new(&state.root, state.hint)?);
        }
    }
    if !enough(state) {
        return Err(ENOSPC);
    }
    let uuid = state.root.uuid;
    edit(sb, state, |state, disk| {
        // Allocate each unit's blocks, as one run or a few.
        let mut runs: KVec<(usize, u64, u64)> = KVec::new();
        for (position, index) in units.indices.iter().copied().enumerate() {
            let blocks = unit_blocks(size, index);
            let mut done = 0;
            while done < blocks {
                let (first, count) = txn(state).allocate_data(disk, blocks - done)?;
                runs.push((position, first, count), GFP_KERNEL)?;
                done += count;
            }
        }
        // Write them all at once and wait, holding the lock.
        let mut transfers: KVec<Run> = KVec::with_capacity(runs.len(), GFP_KERNEL)?;
        let mut done = 0;
        for (number, (position, first, count)) in runs.iter().copied().enumerate() {
            if number > 0 && runs[number - 1].0 != position {
                done = 0;
            }
            // SAFETY: `sb` holds its device.
            unsafe { carryfs_forget_blocks(sb, first, count) };
            transfers.push(
                Run {
                    block: first,
                    count: count as u32,
                    data: units.data[position * UNIT_BYTES + done as usize * BLOCK_BYTES..].as_mut_ptr(),
                },
                GFP_KERNEL,
            )?;
            done += count;
        }
        // SAFETY: Each run points into `units.data`, which outlives the call.
        if unsafe { carryfs_write_runs(sb, transfers.as_ptr(), transfers.len() as u32) } != 0 {
            pr_err!("data write failed in object {object}\n");
            return Err(EIO);
        }
        record(sb, state, disk, object, units, &runs, size, &uuid, times)
    })
}

/// Record the written units: extents, checksums, then the inode; the
/// blocks the file then has.
#[allow(clippy::too_many_arguments)]
fn record(
    sb: *mut super_block,
    state: &mut State,
    disk: &Disk,
    object: u64,
    units: &Units,
    runs: &[(usize, u64, u64)],
    size: u64,
    uuid: &[u8; 16],
    (modified, changed): (Time, Time),
) -> Result<u64> {
    let mut record = read_record(sb, state, object)?;
    let mut allocated = le_u64(&record, ALLOCATED);
    for (position, index) in units.indices.iter().copied().enumerate() {
        let valid = unit_valid(size, index);
        let first_block = index * UNIT_BLOCKS;
        let end = first_block + UNIT_BLOCKS;
        let (floor, found) = read_extents(sb, state, object, first_block, end)?;
        let removed = remove_found(state, disk, object, first_block, end, &found)?;
        // The extent before the unit once the removal trimmed it, which
        // the first run may extend. One that started at the unit is gone.
        let mut before = match floor {
            Some((logical, physical, count, unwritten)) if logical < first_block => {
                Some((logical, physical, count.min(first_block - logical), unwritten))
            }
            Some(_) => extent_floor(sb, state, object, first_block)?,
            None => None,
        };
        allocated = allocated.checked_sub(removed).ok_or_else(|| {
            crate::corrupt(
                state.root.catalog.block,
                crate::ondisk::error::Error::Corrupt("inode allocation count is smaller than its extents"),
            )
        })?;
        if valid == 0 {
            set_checksum(sb, state, disk, object, index, None)?;
            continue;
        }
        let mut logical = first_block;
        for (_, first, count) in runs.iter().filter(|(owner, _, _)| *owner == position) {
            before = Some(put_after(state, disk, object, before, logical, *first, *count)?);
            logical += count;
            allocated += count;
        }
        let mut crc = DataUnitCrc::new(uuid, object, index, valid).map_err(errno)?;
        crc.update(&units.data[position * UNIT_BYTES..position * UNIT_BYTES + valid]);
        set_checksum(sb, state, disk, object, index, Some(crc.finish().map_err(errno)?))?;
    }
    set_u64(&mut record, SIZE, size);
    set_u64(&mut record, ALLOCATED, allocated);
    set_time(&mut record, MODIFIED, modified);
    set_time(&mut record, CHANGED, changed);
    write_record(state, disk, object, &record)?;
    Ok(allocated)
}

/// `VOP_STRATEGY` write: `len` bytes at `data` are `object`'s from
/// `offset`, page-aligned, of a file whose size in the page cache is
/// `cached`. The times are the vnode's; `allocated` gets the file's blocks.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_write(
    sb: *mut super_block,
    object: u64,
    offset: u64,
    len: usize,
    data: *const u8,
    cached: u64,
    modified: *const Time,
    changed: *const Time,
    allocated: *mut u64,
) -> c_int {
    // SAFETY: glue.c passes the buffer's mapped pages and the vnode's times.
    let (data, times) = unsafe { (core::slice::from_raw_parts(data, len), (*modified, *changed)) };
    status(write(sb, object, offset, data, cached, times).map(|blocks| {
        // SAFETY: glue.c passes its result.
        unsafe { *allocated = blocks };
    }))
}

fn write(sb: *mut super_block, object: u64, offset: u64, data: &[u8], cached: u64, times: (Time, Time)) -> Result<u64> {
    let unit = UNIT_BYTES as u64;
    let end = offset.checked_add(data.len() as u64).ok_or(EFBIG)?;
    let mut state = begin(sb)?;
    let stored = le_u64(&read_record(sb, &state, object)?, SIZE);
    if data.is_empty() || offset >= cached {
        return Ok(le_u64(&read_record(sb, &state, object)?, ALLOCATED));
    }
    let (first, last) = (offset / unit, (end - 1) / unit);
    // Growth stops at the last unit written, so a later batch never takes an
    // unwritten hole for a backed partial tail.
    let size = cached.min((last + 1) * unit).max(stored);
    // A stored partial tail that the file grew past changes its valid
    // length, and so its checksum and blocks ("Growing a file").
    let tail = (size > stored && stored % unit != 0)
        .then_some(stored / unit)
        .filter(|tail| !(first..=last).contains(tail));
    let mut units = Units::new();
    if let Some(tail) = tail.filter(|tail| *tail < first) {
        units.add(sb, &state, object, stored, tail, true)?;
    }
    for index in first..=last {
        let start = index * unit;
        let (low, high) = (offset.max(start), end.min(start + unit));
        // The old content matters unless the new bytes cover every valid one.
        let whole = low == start && high >= start + unit_valid(size, index) as u64;
        let content = units.add(sb, &state, object, stored, index, !whole)?;
        content[(low - start) as usize..(high - start) as usize]
            .copy_from_slice(&data[(low - offset) as usize..(high - offset) as usize]);
    }
    if let Some(tail) = tail.filter(|tail| *tail > last) {
        units.add(sb, &state, object, stored, tail, true)?;
    }
    write_units(sb, &mut state, object, &mut units, size, times)
}

/// `VOP_SETATTR` of a size: change `object`'s size to `size` once glue.c
/// wrote its dirty pages. The partial tail unit's valid length changes, so
/// it is rewritten whole, from its stored content; whole units past the new
/// size go in steps that each leave a consistent file.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_truncate(sb: *mut super_block, object: u64, size: u64, allocated: *mut u64) -> c_int {
    status(truncate(sb, object, size).map(|blocks| {
        // SAFETY: glue.c passes its result.
        unsafe { *allocated = blocks };
    }))
}

fn truncate(sb: *mut super_block, object: u64, size: u64) -> Result<u64> {
    let unit = UNIT_BYTES as u64;
    let old = le_u64(&read_record(sb, &*begin(sb)?, object)?, SIZE);
    if size < old {
        // Whole units past the new size first, each step a valid file whose
        // size stays rounded up to the kept units.
        let keep = size.div_ceil(unit) * UNIT_BLOCKS;
        loop {
            let mut state = begin(sb)?;
            let done = edit(sb, &mut state, |state, disk| shrink_step(sb, state, disk, object, keep, size))?;
            if done {
                break;
            }
        }
    }
    let mut state = begin(sb)?;
    let stored = le_u64(&read_record(sb, &state, object)?, SIZE);
    let time = now();
    let tail = if size < stored { size } else { stored };
    if size != stored && tail % unit != 0 {
        let mut units = Units::new();
        units.add(sb, &state, object, stored, tail / unit, true)?;
        let allocated = write_units(sb, &mut state, object, &mut units, size, (time, time))?;
        if size < stored {
            return Ok(allocated);
        }
    }
    edit(sb, &mut state, |state, disk| {
        let mut record = read_record(sb, state, object)?;
        let mut allocated = le_u64(&record, ALLOCATED);
        if size <= stored {
            // Truncation also releases storage past EOF in the last unit.
            let (first, end) = (size.div_ceil(BLOCK_BYTES as u64), size.div_ceil(unit) * UNIT_BLOCKS);
            if first < end {
                allocated = allocated
                    .checked_sub(remove_extents(sb, state, disk, object, first, end)?)
                    .ok_or(EIO)?;
            }
        }
        set_u64(&mut record, SIZE, size);
        set_u64(&mut record, ALLOCATED, allocated);
        set_time(&mut record, MODIFIED, time);
        set_time(&mut record, CHANGED, time);
        write_record(state, disk, object, &record)?;
        Ok(allocated)
    })
}

/// Extent records one shrink step removes.
const SHRINK_BATCH: usize = 256;

/// Remove extents and checksums past `keep`; whether removal finished.
/// EOF stays rounded to a whole unit until the tail rewrite, so every
/// intermediate state is valid and removed units are holes.
fn shrink_step(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64, keep: u64, size: u64) -> Result<bool> {
    let prefix = tree::prefix(object, tree::EXTENT);
    let mut seen = 0;
    let mut batch_end = u64::MAX / 2;
    Tree::catalog(sb, state).scan(&tree::numbered_key(object, tree::EXTENT, keep), &mut |key, _| {
        if !key.starts_with(&prefix) {
            return Ok(false);
        }
        if seen == SHRINK_BATCH {
            batch_end = be_u64(key, 9) / UNIT_BLOCKS * UNIT_BLOCKS;
            return Ok(false);
        }
        seen += 1;
        Ok(true)
    })?;
    let done = batch_end == u64::MAX / 2;
    let batch_end = batch_end.max(keep + UNIT_BLOCKS);
    let removed = remove_extents(sb, state, disk, object, keep, batch_end)?;
    clear_checksums(sb, state, disk, object, keep / UNIT_BLOCKS, batch_end / UNIT_BLOCKS)?;
    let mut record = read_record(sb, state, object)?;
    if done {
        let whole_units = size.div_ceil(UNIT_BYTES as u64) * UNIT_BYTES as u64;
        let current = le_u64(&record, SIZE);
        set_u64(&mut record, SIZE, current.min(whole_units));
    }
    let allocated = le_u64(&record, ALLOCATED).saturating_sub(removed);
    set_u64(&mut record, ALLOCATED, allocated);
    let time = now();
    set_time(&mut record, MODIFIED, time);
    set_time(&mut record, CHANGED, time);
    write_record(state, disk, object, &record)?;
    Ok(done)
}

/// Remove at most sixteen whole checksum units from an orphan. Even with
/// one extent per block this bounds the batch to 256 extent records.
pub(crate) fn remove_data_step(sb: *mut super_block, state: &mut State, disk: &Disk, object: u64) -> Result<bool> {
    let prefix = tree::prefix(object, tree::EXTENT);
    let mut first = None;
    Tree::catalog(sb, state).scan(&prefix, &mut |key, _| {
        if key.starts_with(&prefix) {
            first = Some(be_u64(key, 9) / UNIT_BLOCKS * UNIT_BLOCKS);
        }
        Ok(false)
    })?;
    let Some(first) = first else {
        return Ok(true);
    };
    let end = first + 16 * UNIT_BLOCKS;
    let removed = remove_extents(sb, state, disk, object, first, end)?;
    clear_checksums(sb, state, disk, object, first / UNIT_BLOCKS, end / UNIT_BLOCKS)?;
    let mut record = read_record(sb, state, object)?;
    let allocated = le_u64(&record, ALLOCATED).checked_sub(removed).ok_or_else(|| {
        crate::corrupt(
            state.root.catalog.block,
            crate::ondisk::error::Error::Corrupt("orphan allocation count is smaller than its extents"),
        )
    })?;
    set_u64(&mut record, ALLOCATED, allocated);
    write_record(state, disk, object, &record)?;
    Ok(false)
}
