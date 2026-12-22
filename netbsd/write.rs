// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! File data writes and size changes (FORMAT.md section 5, "Read, write,
//! and truncate rules").
//!
//! genfs's putpages hands `VOP_STRATEGY` dirty ranges of a file. Each
//! touched 64 KiB unit is rewritten whole to new blocks: the new bytes over
//! the old unit, read and verified, or zeros. Strategy gathers the units in
//! `Pending` and returns; once enough wait, or a sync asks, they are written
//! in one wave of transfers and checksummed, then their extents and
//! checksums replace the old ones in the open transaction, retiring the old
//! blocks. The volume lock is held from allocation to recording, so no
//! commit sees blocks allocated but unowned.

use core::ffi::c_int;

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::edit::{Disk, Txn};
use crate::file::{carryfs_write_runs, read_unit, unit_blocks, unit_valid, Run, UNIT_BLOCKS};
use crate::namei::{begin, edit, now, read_record, set_time, set_u64, txn, write_record, ALLOCATED, CHANGED, HEADROOM, MODIFIED, SIZE};
use crate::node::Time;
use crate::ondisk::crc::{DataUnitCrc, UNIT_BYTES};
use crate::ondisk::format::{
    checksum_slot, compact_group, set_checksum_slot, TreeKind, BLOCK_BYTES, CHECKSUM_GROUP_BYTES,
    EXTENT_UNWRITTEN, MAINTENANCE_RESERVE,
};
use crate::tree::{self, be_u64, le_u64, Tree};
use crate::volume::{of, Locked, State};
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

/// Units the page cache wrote back that wait to be written together:
/// 8 MiB, enough to keep a device busy in one wave of transfers.
const PENDING_UNITS: usize = 128;

/// One unit of file data waiting to be written: its 64 KiB of content.
struct Unit {
    object: u64,
    index: u64,
    data: KVec<u8>,
}

/// An object with units waiting: the size and times to record with them.
struct Owner {
    object: u64,
    size: u64,
    times: (Time, Time),
}

/// File data the page cache wrote back and that is not yet on disk, units
/// in (object, index) order. Strategy writes complete once their units are
/// here; `flush` writes them all at once and records them. Reads find a
/// unit here before its stored blocks, which still hold the old content.
#[derive(Default)]
pub(crate) struct Pending {
    units: KVec<Unit>,
    owners: KVec<Owner>,
    /// Unit buffers kept from written batches: allocating and freeing
    /// 64 KiB maps and unmaps kernel memory, a TLB shootdown each time.
    spare: KVec<KVec<u8>>,
}

impl Pending {
    fn position(&self, object: u64, index: u64) -> core::result::Result<usize, usize> {
        self.units
            .binary_search_by(|unit| (unit.object, unit.index).cmp(&(object, index)))
    }

    /// The content of `object`'s unit `index`, if it waits here.
    pub(crate) fn unit(&self, object: u64, index: u64) -> Option<&[u8]> {
        self.position(object, index)
            .ok()
            .map(|at| &self.units[at].data[..])
    }

    /// The size `object`'s waiting units record, if any wait.
    pub(crate) fn size(&self, object: u64) -> Option<u64> {
        self.owners
            .iter()
            .find(|owner| owner.object == object)
            .map(|owner| owner.size)
    }

    /// Drop `object`'s units: it is being removed.
    pub(crate) fn discard(&mut self, object: u64) {
        self.units.retain(|unit| unit.object != object);
        self.owners.retain(|owner| owner.object != object);
    }
}

/// What a unit newly added to the pending ones starts as.
#[derive(Clone, Copy)]
enum Start {
    /// Its stored content, or zeros past the stored size: the new bytes
    /// cover only part of it.
    Stored,
    /// The new bytes, this many from the unit's start, cover every valid
    /// one: only the rest needs zeros, for growth later.
    Covered(usize),
}

/// `object`'s unit `index` among the pending ones, added if missing as
/// `start` says, for a file of `stored` bytes.
fn pending_unit<'a>(
    sb: *mut super_block,
    state: &'a mut State,
    object: u64,
    stored: u64,
    index: u64,
    start: Start,
) -> Result<&'a mut [u8]> {
    let at = match state.pending.position(object, index) {
        Ok(at) => at,
        Err(at) => {
            let (mut data, zeroed) = match state.pending.spare.pop() {
                Some(data) => (data, false),
                None => {
                    let mut data = KVec::new();
                    data.resize(UNIT_BYTES, 0, GFP_KERNEL)?;
                    (data, true)
                }
            };
            match start {
                Start::Stored if index * (UNIT_BYTES as u64) < stored => {
                    read_unit(sb, state, object, stored, index, &mut data)?;
                }
                Start::Stored if !zeroed => data.fill(0),
                Start::Covered(len) if !zeroed => data[len..].fill(0),
                _ => {}
            }
            state.pending.units.insert(at, Unit { object, index, data }, GFP_KERNEL)?;
            at
        }
    };
    Ok(&mut state.pending.units[at].data[..])
}

/// Write the pending units and record them. The caller holds the lock. After
/// an error they stay pending, so the next flush writes them once space frees.
pub(crate) fn flush(sb: *mut super_block, state: &mut Locked<'_>) -> Result {
    if state.pending.units.is_empty() {
        return Ok(());
    }
    if state.faulted {
        return Err(EIO);
    }
    commit::make_room(sb, state)?;
    if state.txn.is_none() {
        state.txn = Some(Txn::new(&state.root, state.hint)?);
    }
    let mut batch = Pending {
        units: core::mem::take(&mut state.pending.units),
        owners: core::mem::take(&mut state.pending.owners),
        spare: KVec::new(),
    };
    let result = write_pending(sb, state, &mut batch);
    if result.is_err() {
        state.pending.units = batch.units;
        state.pending.owners = batch.owners;
        return result;
    }
    for unit in batch.units {
        if state.pending.spare.len() < PENDING_UNITS {
            // Only a cache: a buffer that finds no room is freed.
            let _ = state.pending.spare.push(unit.data, GFP_KERNEL);
        }
    }
    Ok(())
}

/// Write `pending`'s units to new blocks, replacing their extents and
/// checksums and recording each owner's size and times.
fn write_pending(sb: *mut super_block, state: &mut Locked<'_>, pending: &mut Pending) -> Result {
    let size_of = |owners: &[Owner], object: u64| {
        owners
            .iter()
            .find(|owner| owner.object == object)
            .map_or(0, |owner| owner.size)
    };
    // Zero each unit past its valid bytes: a block's tail past EOF must be.
    let Pending { units, owners, .. } = pending;
    for unit in units.iter_mut() {
        let valid = unit_valid(size_of(owners, unit.object), unit.index);
        unit.data[valid..].fill(0);
    }
    // Replacing writes may borrow from the reserve up to the blocks they
    // retire (FORMAT.md section 6, "Work budgets").
    let mut needed = 0;
    let mut credit = 0;
    for unit in units.iter() {
        needed += unit_blocks(size_of(owners, unit.object), unit.index);
        credit += mapped(sb, state, unit.object, unit.index * UNIT_BLOCKS, (unit.index + 1) * UNIT_BLOCKS)?;
    }
    let enough = |state: &State| state.free_blocks() >= needed + MAINTENANCE_RESERVE.saturating_sub(credit.min(needed));
    if !enough(state) && state.reclaim_pending {
        // Retired blocks of earlier commits come back once one publishes.
        commit::commit(sb, state)?;
        if state.txn.is_none() {
            state.txn = Some(Txn::new(&state.root, state.hint)?);
        }
    }
    if !enough(state) {
        return Err(ENOSPC);
    }
    let uuid = state.root.uuid;
    edit(sb, state, |state, disk| {
        // Allocate each unit's blocks, as one run or a few.
        let mut runs: KVec<(usize, u64, u64)> = KVec::new();
        for (position, unit) in units.iter().enumerate() {
            let blocks = unit_blocks(size_of(owners, unit.object), unit.index);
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
                    data: units[position].data[done as usize * BLOCK_BYTES..].as_mut_ptr(),
                },
                GFP_KERNEL,
            )?;
            done += count;
        }
        // SAFETY: Each run points into a unit's data, which outlives the call.
        if unsafe { carryfs_write_runs(sb, transfers.as_ptr(), transfers.len() as u32) } != 0 {
            pr_err!("data write failed\n");
            return Err(EIO);
        }
        // Each owner's units are consecutive.
        let mut start = 0;
        while start < units.len() {
            let object = units[start].object;
            let end = start + units[start..].iter().take_while(|unit| unit.object == object).count();
            let owner = owners.iter().find(|owner| owner.object == object).ok_or(EIO)?;
            record(sb, state, disk, &units[start..end], start, &runs, owner, &uuid)?;
            start = end;
        }
        Ok(())
    })
}

/// Record one owner's written units, `units`, at `base` among the batch's:
/// extents, checksums, then the inode.
#[allow(clippy::too_many_arguments)]
fn record(
    sb: *mut super_block,
    state: &mut State,
    disk: &Disk,
    units: &[Unit],
    base: usize,
    runs: &[(usize, u64, u64)],
    owner: &Owner,
    uuid: &[u8; 16],
) -> Result {
    let (object, size, (modified, changed)) = (owner.object, owner.size, owner.times);
    let mut record = read_record(sb, state, object)?;
    let mut allocated = le_u64(&record, ALLOCATED);
    for (position, unit) in units.iter().enumerate() {
        let (index, valid) = (unit.index, unit_valid(size, unit.index));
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
        for (_, first, count) in runs.iter().filter(|(owner, _, _)| *owner == base + position) {
            before = Some(put_after(state, disk, object, before, logical, *first, *count)?);
            logical += count;
            allocated += count;
        }
        let mut crc = DataUnitCrc::new(uuid, object, index, valid).map_err(errno)?;
        crc.update(&unit.data[..valid]);
        set_checksum(sb, state, disk, object, index, Some(crc.finish().map_err(errno)?))?;
    }
    set_u64(&mut record, SIZE, size);
    set_u64(&mut record, ALLOCATED, allocated);
    set_time(&mut record, MODIFIED, modified);
    set_time(&mut record, CHANGED, changed);
    write_record(state, disk, object, &record)
}

/// Whether `VOP_WRITE` may dirty bytes `offset..end` of `object`: writeback
/// reports ENOSPC too late for the writer to see it.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_check_space(sb: *mut super_block, object: u64, offset: u64, end: u64) -> c_int {
    status(check_space(sb, object, offset, end))
}

fn check_space(sb: *mut super_block, object: u64, offset: u64, end: u64) -> Result {
    let mut state = of(sb).lock();
    let first = offset / UNIT_BYTES as u64 * UNIT_BLOCKS;
    let last = end.div_ceil(UNIT_BYTES as u64) * UNIT_BLOCKS;
    let fits = |state: &State, blocks: u64| {
        state.free_blocks() >= blocks + state.pending.units.len() as u64 * UNIT_BLOCKS + HEADROOM
    };
    if fits(&state, last - first) {
        return Ok(());
    }
    // Rewriting mapped blocks borrows from the reserve instead.
    let blocks = last - first - mapped(sb, &state, object, first, last)?;
    if blocks == 0 || fits(&state, blocks) {
        return Ok(());
    }
    flush(sb, &mut state)?;
    // The first commit retires replaced blocks and the second reclaims them.
    commit::commit(sb, &mut state)?;
    commit::commit(sb, &mut state)?;
    if fits(&state, blocks) {
        Ok(())
    } else {
        Err(ENOSPC)
    }
}

/// `VOP_STRATEGY` write: `len` bytes at `data` are `object`'s from
/// `offset`, page-aligned, of a file whose size in the page cache is
/// `cached`. The times are the vnode's; `allocated` gets the file's
/// recorded blocks.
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
    let record = read_record(sb, &state, object)?;
    let (stored, allocated) = (le_u64(&record, SIZE), le_u64(&record, ALLOCATED));
    if data.is_empty() || offset >= cached {
        return Ok(allocated);
    }
    // The size the units already waiting record, else the stored one.
    let base = state.pending.size(object).unwrap_or(stored);
    let (first, last) = (offset / unit, (end - 1) / unit);
    // Growth stops at the last unit written, so a later batch never takes an
    // unwritten hole for a backed partial tail.
    let size = cached.min((last + 1) * unit).max(base);
    // A partial tail that the file grew past changes its valid length, and
    // so its checksum and blocks ("Growing a file").
    if let Some(tail) = (size > base && base % unit != 0)
        .then_some(base / unit)
        .filter(|tail| !(first..=last).contains(tail))
    {
        pending_unit(sb, &mut state, object, stored, tail, Start::Stored)?;
    }
    for index in first..=last {
        let start = index * unit;
        let (low, high) = (offset.max(start), end.min(start + unit));
        // The old content matters unless the new bytes cover every valid one.
        let whole = low == start && high >= start + unit_valid(size, index) as u64;
        let begin = if whole { Start::Covered((high - start) as usize) } else { Start::Stored };
        let content = pending_unit(sb, &mut state, object, stored, index, begin)?;
        content[(low - start) as usize..(high - start) as usize]
            .copy_from_slice(&data[(low - offset) as usize..(high - offset) as usize]);
    }
    match state.pending.owners.iter_mut().find(|owner| owner.object == object) {
        Some(owner) => {
            owner.size = size;
            owner.times = times;
        }
        None => state.pending.owners.push(Owner { object, size, times }, GFP_KERNEL)?,
    }
    if state.pending.units.len() >= PENDING_UNITS {
        flush(sb, &mut state)?;
    }
    Ok(allocated)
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
    let old = {
        // The written-back pages first: the catalog then holds all data.
        let mut state = begin(sb)?;
        if size == 0 {
            state.pending.discard(object);
        }
        flush(sb, &mut state)?;
        le_u64(&read_record(sb, &state, object)?, SIZE)
    };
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
        let mut rewrite = Pending::default();
        let mut data = KVec::new();
        data.resize(UNIT_BYTES, 0, GFP_KERNEL)?;
        read_unit(sb, &mut state, object, stored, tail / unit, &mut data)?;
        rewrite.units.push(Unit { object, index: tail / unit, data }, GFP_KERNEL)?;
        rewrite.owners.push(Owner { object, size, times: (time, time) }, GFP_KERNEL)?;
        write_pending(sb, &mut state, &mut rewrite)?;
        if size < stored {
            return Ok(le_u64(&read_record(sb, &state, object)?, ALLOCATED));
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
