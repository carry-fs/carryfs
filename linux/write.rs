// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Buffered writes, writeback, and size changes (FORMAT.md section 5,
//! "Read, write, and truncate rules").
//!
//! Rewrite dirty 64 KiB units to new blocks, filling missing pages from the
//! cache or verified old data. Replace extents and checksums under the volume
//! lock, retiring old blocks. FORMAT.md permits whole-unit replacement.
//!
//! Hold the volume lock for allocation and recording, but release it during
//! data I/O. Commits wait for `State::writing` so no publication sees unowned
//! allocations. `carryfs_write_done` records submitted writes on a workqueue.
//! One writer prepares each file's batches. Up to `volume::PIPELINE` batches
//! stay in flight and record in allocation order. Size changes hold the file
//! exclusively.

use kernel::bindings;
use kernel::ffi::c_int;
use kernel::page::Page;
use kernel::prelude::*;

use crate::edit::{Disk, Txn};
use crate::file::{read_unit, Unit, UNIT_BLOCKS};
use crate::glue;
use crate::namei::{
    edit, mutate, now, read_record, set_time, set_u64, txn, write_record, ALLOCATED,
};
use crate::ondisk::crc::{DataUnitCrc, UNIT_BYTES};
use crate::ondisk::format::{
    checksum_slot, compact_group, set_checksum_slot, TreeKind, ALLOCATION_GROUP_BLOCKS, BLOCK_BYTES,
    CHECKSUM_GROUP_BYTES, MAINTENANCE_RESERVE, EXTENT_UNWRITTEN,
};
use crate::tree::{self, be_u64, le_u64, Tree};
use crate::vfs::{Folio, Inode};
use crate::volume::{self, State};
use crate::{commit, errno, reserve};

/// Units one hold of the volume lock writes: 4 MiB, enough to keep a
/// device busy between waits.
const BATCH: usize = 64;
const SECTORS_PER_BLOCK: u64 = (BLOCK_BYTES / 512) as u64;
/// Free blocks a new reservation, or a write without one, must leave.
pub(crate) const WRITE_HEADROOM: u64 = MAINTENANCE_RESERVE + 8_192;

/// The extents of an object overlapping a logical block range, clipped to
/// it: logical start, physical start, count, and whether unwritten. One
/// catalog walk answers every question a writer asks about the range while
/// it holds the volume lock.
pub(crate) struct Extents(KVec<(u64, u64, u64, bool)>);

impl Extents {
    pub(crate) fn read(sb: *mut bindings::super_block, state: &State, object: u64, first: u64, end: u64) -> Result<Self> {
        let mut runs = KVec::new();
        let prefix = tree::prefix(object, tree::EXTENT);
        let catalog = Tree::catalog(sb, state);
        let mut add = |key: &[u8], value: &[u8]| -> Result {
            if !key.starts_with(&prefix) { return Ok(()); }
            let logical = be_u64(key, 9);
            let low = first.max(logical);
            let high = end.min(logical + (le_u64(value, 8) & u64::from(u32::MAX)));
            let unwritten = le_u64(value, 8) >> 32 == u64::from(EXTENT_UNWRITTEN);
            if low < high { runs.push((low, le_u64(value, 0) + low - logical, high - low, unwritten), GFP_KERNEL)?; }
            Ok(())
        };
        catalog.floor(&tree::numbered_key(object, tree::EXTENT, first), &mut add)?;
        catalog.scan(&tree::numbered_key(object, tree::EXTENT, first + 1), &mut |key, value| {
            if !key.starts_with(&prefix) || be_u64(key, 9) >= end { return Ok(false); }
            add(key, value)?;
            Ok(true)
        })?;
        Ok(Self(runs))
    }

    /// Runs within `[first, end)`, as logical start, physical start, count.
    fn within(&self, first: u64, end: u64) -> impl Iterator<Item = (u64, u64, u64, bool)> + '_ {
        self.0.iter().filter_map(move |&(logical, physical, count, unwritten)| {
            let low = first.max(logical);
            let high = end.min(logical + count);
            (low < high).then(|| (low, physical + low - logical, high - low, unwritten))
        })
    }

    /// Unwritten mappings within `[first, end)`.
    pub(crate) fn unwritten(&self, first: u64, end: u64) -> Result<KVec<(u64, u64, u64)>> {
        let mut runs = KVec::new();
        for (logical, physical, count, unwritten) in self.within(first, end) {
            if unwritten { runs.push((logical, physical, count), GFP_KERNEL)?; }
        }
        Ok(runs)
    }

    fn unwritten_blocks(&self, first: u64, end: u64) -> u64 {
        self.within(first, end).filter(|run| run.3).map(|run| run.2).sum()
    }

    /// Mapped blocks within `[first, end)`, written or not.
    pub(crate) fn mapped(&self, first: u64, end: u64) -> u64 {
        self.within(first, end).map(|run| run.2).sum()
    }
}

pub(crate) fn mapped_blocks(sb: *mut bindings::super_block, state: &State, object: u64, first: u64, end: u64) -> Result<u64> {
    Ok(Extents::read(sb, state, object, first, end)?.mapped(first, end))
}

fn needed(extents: &Extents, size: u64, units: &[Pending]) -> u64 {
    let mut needed = 0;
    for unit in units {
        let first = unit.index * UNIT_BLOCKS;
        let blocks = unit_blocks(size, unit.index);
        needed += blocks - extents.unwritten_blocks(first, first + blocks);
    }
    needed
}

/// A unit being written: its content and the folios under writeback for it.
struct Pending {
    index: u64,
    pages: KVec<Page>,
    present: u16,
    folios: KVec<*mut bindings::folio>,
}

/// The size field of an inode record.
fn record_size(record: &[u8]) -> u64 {
    le_u64(record, 16)
}

/// Copy block `index` of a folio into a bounce page.
fn copy_block(folio: &Folio, index: usize, page: &Page) {
    folio.with_block(index, |source| page_bytes(page).copy_from_slice(source));
}

/// The blocks of the folio writeback holds locked, which `fill` must not
/// lock again.
type Held = Option<core::ops::Range<u64>>;

fn page_bytes(page: &Page) -> &mut [u8] {
    // SAFETY: The page is private to the writer and holds `BLOCK_BYTES`.
    unsafe {
        core::slice::from_raw_parts_mut(
            glue::carryfs_page_address(page.as_ptr()).cast::<u8>(),
            BLOCK_BYTES,
        )
    }
}

/// Collects dirty units of one file and writes them in batches.
struct Writer<'a> {
    inode: &'a Inode,
    sb: *mut bindings::super_block,
    mapping: *mut bindings::address_space,
    object: u64,
    units: KVec<Pending>,
    /// Truncate's tail rewrite, the one write that may lower the stored size.
    truncate: bool,
    /// Writeback: return once the writes are submitted.
    asynchronous: bool,
}

impl<'a> Writer<'a> {
    fn new(inode: &'a Inode) -> Self {
        Self {
            inode,
            sb: inode.super_block().as_ptr(),
            mapping: inode.mapping(),
            object: inode.object(),
            units: KVec::new(),
            truncate: false,
            asynchronous: false,
        }
    }

    /// The pending unit `index`, added in order if new.
    fn pending(&mut self, index: u64) -> Result<&mut Pending> {
        let position = self.units.iter().position(|unit| unit.index >= index);
        let position = match position {
            Some(position) if self.units[position].index == index => position,
            position => {
                let mut pages = KVec::with_capacity(UNIT_BLOCKS as usize, GFP_KERNEL)?;
                for _ in 0..UNIT_BLOCKS {
                    pages.push(Page::alloc_page(GFP_KERNEL | __GFP_ZERO)?, GFP_KERNEL)?;
                }
                let unit = Pending {
                    index,
                    pages,
                    present: 0,
                    folios: KVec::new(),
                };
                let position = position.unwrap_or(self.units.len());
                self.units.reserve(1, GFP_KERNEL)?;
                self.units.insert_within_capacity(position, unit)?;
                position
            }
        };
        Ok(&mut self.units[position])
    }

    /// Add the stored partial tail unit when the file grew past it: its
    /// valid length, and so its checksum and block count, change with the
    /// size (FORMAT.md section 5, "Growing a file").
    fn add_tail(&mut self) -> Result {
        let stored = {
            let state = volume::of(self.sb).lock();
            match state.planned_size(self.object) {
                Some(planned) => planned,
                None => record_size(&read_record(self.sb, &state, self.object)?),
            }
        };
        let size = self.inode.size();
        if size > stored && stored % UNIT_BYTES as u64 != 0 {
            self.pending(stored / UNIT_BYTES as u64)?;
        }
        Ok(())
    }

    /// Take a dirty folio from writeback: copy it, start its writeback, and
    /// unlock it.
    fn add_folio(&mut self, folio: &Folio) -> Result {
        let block = folio.first_block();
        let unit = self.pending(block / UNIT_BLOCKS)?;
        let slot = (block % UNIT_BLOCKS) as usize;
        for index in 0..folio.blocks() {
            copy_block(folio, index, &unit.pages[slot + index]);
            unit.present |= 1 << (slot + index);
        }
        unit.folios.push(folio.as_ptr(), GFP_KERNEL)?;
        // SAFETY: Writeback handed the folio over locked; its writeback
        // ends after the batch is written, in `flush`.
        unsafe { glue::carryfs_folio_start_writeback(folio.as_ptr()) };
        Ok(())
    }

    /// Fill each unit's missing pages: uptodate page-cache pages first, then
    /// the old unit, read and verified, then zeros. `held` are the blocks of
    /// a folio the caller holds locked, which is still dirty: they are filled
    /// from the old unit, and written with their own unit later.
    fn fill(&mut self, held: &Held) -> Result {
        let source_size = {
            let mut state = volume::of(self.sb).lock();
            // A batch in flight may record this file's size and units while
            // this one reads them: a unit with missing pages waits for it,
            // or it would read old extents for a new size, or zero pages it
            // wrote. Whole units read nothing and keep the pipeline.
            let full = (1u32 << UNIT_BLOCKS) - 1;
            if self.units.iter().any(|unit| u32::from(unit.present) != full) {
                state.wait_recorded(self.object);
            }
            record_size(&read_record(self.sb, &state, self.object)?)
        };
        for unit in self.units.iter_mut() {
            let mut old: Option<Unit> = None;
            for slot in 0..UNIT_BLOCKS as usize {
                if unit.present & (1 << slot) != 0 {
                    continue;
                }
                let block = unit.index * UNIT_BLOCKS + slot as u64;
                let folio = if held.as_ref().is_some_and(|held| held.contains(&block)) {
                    core::ptr::null_mut()
                } else {
                    // SAFETY: The mapping belongs to a referenced inode.
                    unsafe { glue::carryfs_cached_folio(self.mapping, block) }
                };
                if !folio.is_null() {
                    // SAFETY: `carryfs_cached_folio` returned the folio
                    // holding `block`, locked.
                    let cached = unsafe { Folio::from_raw(folio) };
                    copy_block(cached, (block - cached.first_block()) as usize, &unit.pages[slot]);
                    // SAFETY: `carryfs_cached_folio` locked and referenced it.
                    unsafe { glue::carryfs_folio_unlock_put(folio) };
                } else if block * (BLOCK_BYTES as u64) < source_size {
                    if old.is_none() {
                        old = Some(read_unit(self.sb, self.object, source_size, unit.index)?);
                    }
                    if let Some(old) = &old {
                        old.copy_into(slot, page_bytes(&unit.pages[slot]));
                    }
                } else {
                    page_bytes(&unit.pages[slot]).fill(0);
                }
                unit.present |= 1 << slot;
            }
        }
        Ok(())
    }

    /// Write the collected units and record them, then end their folios'
    /// writeback, now or, for writeback, once the writes complete. Returns
    /// the error to report on the mapping, if any. `held` is as for `fill`.
    fn flush(&mut self, held: Held) -> Result {
        if self.units.is_empty() {
            return Ok(());
        }
        let (sb, object) = (self.sb, self.object);
        volume::of(sb).lock().claim_writer(object);
        // A size change between reading the tail and allocating retries.
        let mut result = Err(EAGAIN);
        let mut allocation = None;
        for _ in 0..3 {
            result = self
                .add_tail()
                .and_then(|()| self.fill(&held))
                .and_then(|()| self.allocate())
                .map(|allocated| allocation = Some(allocated));
            if result != Err(EAGAIN) {
                break;
            }
        }
        // The next batch may be prepared while this one is written.
        volume::of(sb).lock().end_writer(object);
        let Some(allocation) = allocation else {
            let mut state = volume::of(sb).lock();
            release_units(&mut state, object, &self.units);
            drop(state);
            return finish(self.inode, &mut self.units, result.map(|()| None));
        };
        let mut batch = Batch {
            inode: self.inode.as_ptr(),
            units: core::mem::take(&mut self.units),
            allocation,
        };
        if self.asynchronous {
            let empty = Batch {
                inode: batch.inode,
                units: KVec::new(),
                allocation: Allocation {
                    size: 0,
                    stored: 0,
                    ticket: 0,
                    runs: KVec::new(),
                    reused: KVec::new(),
                    uuid: [0; 16],
                    checksums: KVec::new(),
                },
            };
            if let Ok(mut boxed) = KBox::new(empty, GFP_KERNEL) {
                core::mem::swap(&mut *boxed, &mut batch);
                let bio = queue_units(sb, &boxed.units, &boxed.allocation);
                if bio.is_null() {
                    return complete_boxed(boxed, Ok(()));
                }
                let raw = KBox::into_raw(boxed);
                // SAFETY: `bio` is the last of the chain, not yet submitted;
                // the batch lives until `carryfs_write_done` takes it back.
                if unsafe { glue::carryfs_submit_write(bio, raw.cast()) } == 0 {
                    return Ok(());
                }
                // SAFETY: Not submitted: the batch is still ours.
                let boxed = unsafe { KBox::from_raw(raw) };
                // SAFETY: As above.
                let written = unsafe { wait(bio) };
                return complete_boxed(boxed, written);
            }
        }
        let bio = queue_units(sb, &batch.units, &batch.allocation);
        // SAFETY: `bio` is null or the last of the chain, not yet submitted.
        let written = if bio.is_null() { Ok(()) } else { unsafe { wait(bio) } };
        forget_cached(sb, &batch.allocation);
        let written = written.and_then(|()| batch.checksum(object));
        let mut state = volume::of(sb).lock();
        state.wait_turn(object, batch.allocation.ticket);
        let result = complete_turn(state, &mut batch, written);
        self.units = core::mem::take(&mut batch.units);
        result
    }

    /// Allocate blocks for the collected units, under the volume lock. Until
    /// `complete` records or releases them, `State::writing` holds commits
    /// back, so no publication sees blocks allocated but unowned.
    fn allocate(&mut self) -> Result<Allocation> {
        let (sb, object, inode, truncate) = (self.sb, self.object, self.inode, self.truncate);
        // A reclaiming commit may wait for writes in flight if reclaim
        // re-entered the filesystem.
        let _nofs = volume::NoFs::new();
        let units = &self.units;
        // Dirty units reserved their blocks, so writeback may use the
        // reserve kept for metadata edits rather than lose accepted data.
        // The stored partial tail it rewrites when a file grew has no
        // reservation of its own; the headroom reservations leave covers
        // it. Replacing writes are funded from the reserve only up to the
        // number of blocks they retire.
        let spare = |state: &State, extents: &Extents, needed: u64| -> Result<bool> {
            let free = reserve::available_to(state, object, units.iter().map(|unit| unit.index));
            let mut credit = 0;
            // Only written blocks are retired; unwritten ones are filled in place.
            for unit in units {
                let (first, end) = (unit.index * UNIT_BLOCKS, unit.index * UNIT_BLOCKS + unit_blocks(inode.size(), unit.index));
                credit += extents.mapped(first, end).checked_sub(extents.unwritten_blocks(first, end)).ok_or(EIO)?;
            }
            Ok(needed == 0 || free >= needed + MAINTENANCE_RESERVE.saturating_sub(credit.min(needed)))
        };
        // Units are in order. Extents read under the lock stay valid until
        // it is released: a batch in flight records only under the lock.
        let span = (
            units.first().map_or(0, |unit| unit.index * UNIT_BLOCKS),
            units.last().map_or(0, |unit| (unit.index + 1) * UNIT_BLOCKS),
        );
        let read = |state: &State| Extents::read(sb, state, object, span.0, span.1);
        let mut state = volume::of(sb).lock();
        let mut extents = read(&state)?;
        // A prior batch may be consuming these same unwritten mappings.
        let consumes_reservation = units
            .iter()
            .any(|unit| extents.unwritten_blocks(unit.index * UNIT_BLOCKS, (unit.index + 1) * UNIT_BLOCKS) > 0);
        if consumes_reservation {
            state.wait_recorded(object);
            extents = read(&state)?;
        }
        loop {
            let wanted = needed(&extents, inode.size(), units);
            if spare(&state, &extents, wanted)? { break; }
            if state.writing > 0 { state.wait_for_writes(); }
            else if state.reclaimable() { commit::commit(sb, &mut state)?; }
            else { return Err(ENOSPC); }
            extents = read(&state)?;
        }
        commit::make_room(sb, &mut state)?;
        if state.txn.is_none() { state.txn = Some(Txn::new(&state.root, state.hint)?); }
        // Keep the lock from the space check through allocation so another
        // writer cannot consume the copy-on-write headroom between them.
        let allocation = edit(sb, &mut state, |state, disk| {
            // Batches in flight record first: build on their size.
            let stored = match state.planned_size(object) {
                Some(planned) => planned,
                None => record_size(&read_record(sb, state, object)?),
            };
            // Preserve the stored size during an unfinished truncate; shrinking
            // it early leaves extents past EOF (fstests generic/476).
            // Limit growth to this batch's last unit so the next batch never
            // treats an unwritten hole as a backed partial tail.
            let end = units
                .last()
                .map_or(0, |unit| (unit.index + 1) * UNIT_BYTES as u64);
            let size = if truncate {
                inode.size()
            } else {
                inode.size().min(end).max(stored)
            };
            if size > stored
                && stored % UNIT_BYTES as u64 != 0
                && !units
                    .iter()
                    .any(|unit| unit.index == stored / UNIT_BYTES as u64)
            {
                // The tail moved since `add_tail`; retry before any edit.
                return Err(EAGAIN);
            }
            // `make_room` may have committed, waiting with the lock released.
            let extents = read(state)?;
            let needed = needed(&extents, size, units);
            if !spare(state, &extents, needed)? {
                return Err(ENOSPC);
            }
            let mut runs: KVec<(usize, u64, u64)> = KVec::new();
            let mut reused: KVec<(u64, u64)> = KVec::new();
            for (position, unit) in units.iter().enumerate() {
                let blocks = unit_blocks(size, unit.index);
                let first_logical = unit.index * UNIT_BLOCKS;
                let reserved = extents.unwritten(first_logical, first_logical + blocks)?;
                let mut done = 0;
                while done < blocks {
                    runs.reserve(1, GFP_KERNEL).or_else(|error| {
                        release(state, disk, &runs, &reused)?;
                        Err(Error::from(error))
                    })?;
                    let logical = first_logical + done;
                    let mapped = reserved.iter().find(|(first, _, count)| *first <= logical && logical < *first + *count);
                    if let Some((first, physical, count)) = mapped {
                        let take = (*first + *count - logical).min(blocks - done);
                        let physical = *physical + logical - *first;
                        reused.push((physical, take), GFP_KERNEL)?;
                        runs.push_within_capacity((position, physical, take)).map_err(|_| ENOMEM)?;
                        done += take;
                        continue;
                    }
                    let gap = reserved.iter().filter(|(first, _, _)| *first > logical).map(|(first, _, _)| *first - logical).min().unwrap_or(blocks - done);
                    match txn(state).allocate_data(disk, gap.min(blocks - done)) {
                        Ok((first, count)) => {
                            runs.push_within_capacity((position, first, count)).map_err(|_| ENOMEM)?;
                            done += count;
                        }
                        Err(error) => { release(state, disk, &runs, &reused)?; return Err(error); }
                    }
                }
            }
            // The allocation takes over the reservations of units with no
            // folio dirty again, so the blocks are not counted twice while
            // the data is written.
            state.reservations.release_clean(object, |unit| {
                units.binary_search_by_key(&unit, |pending| pending.index).is_ok()
            });
            state.writing += 1;
            let ticket = state.issue(object, size);
            Ok(Allocation {
                size,
                stored,
                ticket,
                runs,
                reused,
                uuid: state.root.uuid,
                checksums: KVec::new(),
            })
        })?;
        Ok(allocation)
    }
}

/// Blocks allocated for a writer's units, for a file of `size` bytes whose
/// record held `stored`.
struct Allocation {
    size: u64,
    stored: u64,
    /// The batch's place in its object's order of recording.
    ticket: u64,
    /// Unit position, first block, and count.
    runs: KVec<(usize, u64, u64)>,
    /// Blocks already owned by unwritten extents; failed writes leave them reserved.
    reused: KVec<(u64, u64)>,
    /// The volume's, for the units' checksums.
    uuid: [u8; 16],
    /// Each unit's checksum, by position, computed once the data is
    /// written and before recording, so not under the volume lock.
    checksums: KVec<u32>,
}

impl Batch {
    /// Checksum the units' valid bytes (FORMAT.md section 5). A unit with
    /// none gets 0, unused.
    fn checksum(&mut self, object: u64) -> Result {
        let (uuid, size) = (self.allocation.uuid, self.allocation.size);
        for unit in self.units.iter() {
            let valid = unit_valid(size, unit.index);
            let crc = if valid == 0 {
                0
            } else {
                let mut crc = DataUnitCrc::new(&uuid, object, unit.index, valid).map_err(errno)?;
                for (index, page) in unit.pages.iter().enumerate().take(valid.div_ceil(BLOCK_BYTES)) {
                    let len = (valid - index * BLOCK_BYTES).min(BLOCK_BYTES);
                    crc.update(&page_bytes(page)[..len]);
                }
                crc.finish().map_err(errno)?
            };
            self.allocation.checksums.push(crc, GFP_KERNEL)?;
        }
        Ok(())
    }
}

/// Units allocated for writing, until recorded.
struct Batch {
    /// Live while its folios are under writeback: eviction waits for them.
    inode: *mut bindings::inode,
    units: KVec<Pending>,
    allocation: Allocation,
}

/// Completion of a write submitted by `Writer::flush`, on the I/O
/// workqueue. Errors went to the mapping, for fsync.
#[no_mangle]
unsafe extern "C" fn carryfs_write_done(batch: *mut core::ffi::c_void, status: c_int) {
    // SAFETY: `flush` passed a batch it leaked for this call.
    let boxed = unsafe { KBox::from_raw(batch.cast::<Batch>()) };
    let written = if status == 0 { Ok(()) } else { Err(EIO) };
    let _ = complete_boxed(boxed, written);
}

/// Complete a batch written asynchronously: record it now if its turn has
/// come, or park it for the batch before it to record.
fn complete_boxed(mut boxed: KBox<Batch>, written: Result) -> Result {
    // SAFETY: The folios under writeback keep the inode alive.
    let inode = unsafe { Inode::from_raw(boxed.inode) };
    let (sb, object, ticket) = (inode.super_block().as_ptr(), inode.object(), boxed.allocation.ticket);
    forget_cached(sb, &boxed.allocation);
    let written = written.and_then(|()| boxed.checksum(object));
    let mut state = volume::of(sb).lock();
    if !state.is_turn(object, ticket) {
        let errno = written.err().map_or(0, |error| error.to_errno());
        state.park(object, ticket, KBox::into_raw(boxed).expose_provenance(), errno);
        return Ok(());
    }
    complete_turn(state, &mut boxed, written)
}

/// Record `batch`, whose turn it is, and any parked batches after it, then
/// finish them without the lock. `batch`'s own result.
fn complete_turn(mut state: volume::Locked<'_>, batch: &mut Batch, written: Result) -> Result {
    // SAFETY: As above.
    let inode = unsafe { Inode::from_raw(batch.inode) };
    let object = inode.object();
    let result = record_batch(&mut state, inode, batch, written);
    let mut next: [Option<(KBox<Batch>, Result<Option<u64>>)>; volume::PIPELINE] =
        Default::default();
    for slot in next.iter_mut() {
        let Some((address, errno)) = state.take_parked(object) else {
            break;
        };
        // SAFETY: `complete_boxed` parked a batch it leaked.
        let mut parked = unsafe {
            KBox::from_raw(core::ptr::with_exposed_provenance_mut::<Batch>(address))
        };
        let written = if errno == 0 { Ok(()) } else { Err(Error::from_errno(errno)) };
        let recorded = record_batch(&mut state, inode, &mut parked, written);
        *slot = Some((parked, recorded));
    }
    state.notify();
    drop(state);
    let own = finish(inode, &mut batch.units, result);
    for (mut parked, recorded) in next.into_iter().flatten() {
        // Parked batches come from writeback, whose caller returned: their
        // error is reported once, on the mapping, by `finish` itself.
        let _ = finish(inode, &mut parked.units, recorded);
    }
    own
}

/// Record a batch whose turn it is, or release its blocks if its write
/// failed; release its units' reservations. The blocks the file then has.
fn record_batch(
    state: &mut volume::Locked<'_>,
    inode: &Inode,
    batch: &mut Batch,
    written: Result,
) -> Result<Option<u64>> {
    let (sb, object) = (inode.super_block().as_ptr(), inode.object());
    let result = edit(sb, state, |state, disk| {
        record(sb, state, disk, inode, &batch.units, &batch.allocation, written)
    });
    state.end_write();
    state.recorded(object);
    release_units(state, object, &batch.units);
    result.map(Some)
}

/// Release the reservations of `units`, written or lost: their taken
/// folios are clean now.
fn release_units(state: &mut State, object: u64, units: &[Pending]) {
    state.reservations.release_clean(object, |unit| {
        units.binary_search_by_key(&unit, |pending| pending.index).is_ok()
    });
}

/// After recording, without the lock: set the inode's blocks, and end the
/// units' folios' writeback, setting the mapping's error if dirty data was
/// lost.
fn finish(inode: &Inode, units: &mut KVec<Pending>, result: Result<Option<u64>>) -> Result {
    if let Ok(Some(allocated)) = result {
        inode.set_blocks(allocated);
    }
    // Only lost dirty folios are the mapping's error, for a later fsync;
    // truncate's tail rewrite has none and reports to its caller. Set it
    // while the folios under writeback still keep the inode alive.
    let dirty = units.iter().any(|unit| !unit.folios.is_empty());
    if let (Err(error), true) = (result, dirty) {
        // SAFETY: As above.
        unsafe { glue::carryfs_mapping_error(inode.mapping(), error.to_errno()) };
    }
    for unit in units.iter() {
        for folio in unit.folios.iter() {
            // SAFETY: `add_folio` started this folio's writeback. The inode
            // may go once the last ends.
            unsafe { bindings::folio_end_writeback(*folio) };
        }
    }
    units.clear();
    result.map(drop)
}

/// Record the written units: extents, checksums, then the inode; the
/// blocks the file then has. A failed write releases its blocks.
fn record(
    sb: *mut bindings::super_block,
    state: &mut State,
    disk: &Disk,
    inode: &Inode,
    units: &[Pending],
    allocation: &Allocation,
    written: Result,
) -> Result<u64> {
    let (object, size, runs) = (inode.object(), allocation.size, &allocation.runs);
    if let Err(error) = written {
        pr_err!("data write failed in object {object}\n");
        release(state, disk, runs, &allocation.reused)?;
        return Err(error);
    }
    let mut record = read_record(sb, state, object)?;
    if record_size(&record) != allocation.stored {
        // Batches record in order, each on the size the one before it
        // planned: the one before failed, and logged why, or this is a bug.
        // Fail rather than record units sized for another size.
        pr_err!("object {object}: size is not the one this write batch built on\n");
        release(state, disk, runs, &allocation.reused)?;
        return Err(EIO);
    }
    let mut allocated = le_u64(&record, ALLOCATED);
    for (position, unit) in units.iter().enumerate() {
        let valid = unit_valid(size, unit.index);
        let first_block = unit.index * UNIT_BLOCKS;
        let (end, written_end) = (first_block + UNIT_BLOCKS, first_block + unit_blocks(size, unit.index));
        // One walk finds the extents the unit replaces, the unwritten ones
        // past its written blocks, which stay, and the extent before it.
        let (floor, found) = read_extents(sb, state, object, first_block, end)?;
        let mut tail: KVec<(u64, u64, u64)> = KVec::new();
        for (logical, physical, count, unwritten) in found.iter().copied() {
            let (low, high) = (written_end.max(logical), end.min(logical + count));
            if unwritten && low < high {
                tail.push((low, physical + low - logical, high - low), GFP_KERNEL)?;
            }
        }
        let mut protected = KVec::new();
        protected.extend_from_slice(&allocation.reused, GFP_KERNEL)?;
        for (_, physical, count) in tail.iter().copied() { protected.push((physical, count), GFP_KERNEL)?; }
        let removed = remove_found(state, disk, object, first_block, end, &protected, &found)?;
        // The extent before the unit once the removal trimmed it, which the
        // first run may extend. One that started at the unit is gone; the
        // walk did not see the extent before that one.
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
                crate::ondisk::error::Error::Corrupt(
                    "inode allocation count is smaller than its extents",
                ),
            )
        })?;
        for (logical, physical, count) in tail.iter().copied() {
            put_raw_extent(state, disk, object, logical, physical, count, true)?;
            allocated += count;
        }
        if valid == 0 {
            set_checksum(sb, state, disk, object, unit.index, None)?;
            continue;
        }
        let mut logical = first_block;
        for (_, first, count) in runs.iter().filter(|(owner, _, _)| *owner == position) {
            before = Some(put_after(state, disk, object, before, logical, *first, *count)?);
            logical += count;
            allocated += count;
        }
        let crc = *allocation.checksums.get(position).ok_or(EIO)?;
        set_checksum(sb, state, disk, object, unit.index, Some(crc))?;
    }
    set_u64(&mut record, 16, size);
    set_u64(&mut record, ALLOCATED, allocated);
    // Writes stamped the inode's times.
    let (modified, changed) = inode.times();
    set_time(&mut record, 56, modified);
    set_time(&mut record, 72, changed);
    write_record(state, disk, object, &record)?;
    Ok(allocated)
}

/// Queue writes of the units to the runs allocated for them, plugged so the
/// block layer merges adjacent units; the last bio of the chain, not yet
/// submitted, or null if there is nothing to write.
fn queue_units(
    sb: *mut bindings::super_block,
    units: &[Pending],
    allocation: &Allocation,
) -> *mut bindings::bio {
    let (size, runs) = (allocation.size, &allocation.runs);
    for unit in units {
        // Zero the last block past the unit's valid bytes.
        if let Some(last) = unit_blocks(size, unit.index).checked_sub(1) {
            let valid = unit_valid(size, unit.index);
            page_bytes(&unit.pages[last as usize])[valid - last as usize * BLOCK_BYTES..].fill(0);
        }
    }
    // SAFETY: Finished below, on this task.
    let plug = unsafe { glue::carryfs_plug_start() };
    let mut bio: *mut bindings::bio = core::ptr::null_mut();
    // Each unit's runs are consecutive; `done` counts its blocks queued.
    let mut done = 0;
    for (index, (position, first, count)) in runs.iter().copied().enumerate() {
        if index > 0 && runs[index - 1].0 != position {
            done = 0;
        }
        // SAFETY: `sb` holds its block device.
        unsafe { glue::carryfs_clean_aliases(sb, first, count) };
        let pages = &units[position].pages[done as usize..(done + count) as usize];
        bio = write_run(sb, bio, first, pages);
        done += count;
    }
    // SAFETY: Started above.
    unsafe { glue::carryfs_plug_finish(plug) };
    bio
}

/// Invalidate buffer-cache copies after writing, before recording exposes
/// them to `file::small_read`. Call without the volume lock because invalidation
/// waits for reads in flight.
fn forget_cached(sb: *mut bindings::super_block, allocation: &Allocation) {
    for (_, first, count) in allocation.runs.iter().copied() {
        // SAFETY: `sb` holds its block device.
        unsafe { glue::carryfs_forget_blocks(sb, first, count) };
    }
}

/// Submit `bio`, the last of a chain, and wait for the chain.
///
/// # Safety
///
/// `bio` must be the unsubmitted last bio of a chain whose pages outlive
/// the call.
unsafe fn wait(bio: *mut bindings::bio) -> Result {
    // SAFETY: As the caller promised.
    let status = unsafe {
        let status = bindings::submit_bio_wait(bio);
        bindings::bio_put(bio);
        status
    };
    if status != 0 {
        return Err(EIO);
    }
    Ok(())
}

/// Bytes of unit `index` within a file of `size` bytes.
fn unit_valid(size: u64, index: u64) -> usize {
    size.saturating_sub(index * UNIT_BYTES as u64)
        .min(UNIT_BYTES as u64) as usize
}

/// Blocks unit `index` needs within a file of `size` bytes.
fn unit_blocks(size: u64, index: u64) -> u64 {
    unit_valid(size, index).div_ceil(BLOCK_BYTES) as u64
}

/// Queue a write of `pages` to the blocks from `first`, chained after
/// `previous`, which is submitted now; returns the new last bio.
fn write_run(
    sb: *mut bindings::super_block,
    previous: *mut bindings::bio,
    first: u64,
    pages: &[Page],
) -> *mut bindings::bio {
    // SAFETY: `sb` holds its block device; GFP_KERNEL allocation does not fail.
    let bio =
        unsafe { glue::carryfs_bio_alloc_write(sb, first * SECTORS_PER_BLOCK, pages.len() as u32) };
    for page in pages {
        // SAFETY: The bio was sized for these pages, so each fits.
        let added = unsafe { bindings::bio_add_page(bio, page.as_ptr(), BLOCK_BYTES as u32, 0) };
        debug_assert_eq!(added, BLOCK_BYTES as i32);
    }
    if !previous.is_null() {
        // SAFETY: `bio` completes only after `previous`, submitted here.
        unsafe {
            bindings::bio_chain(previous, bio);
            bindings::submit_bio(previous);
        }
    }
    bio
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
fn extent_floor(sb: *mut bindings::super_block, state: &State, object: u64, at: u64) -> Result<Option<ExtentRun>> {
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
    sb: *mut bindings::super_block,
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

/// Remove `object`'s extents within logical blocks `start..end`, keeping the
/// parts outside and retiring the blocks inside except `reused` ones, which
/// the caller maps again; the blocks removed.
fn remove_extents(
    sb: *mut bindings::super_block,
    state: &mut State,
    disk: &Disk,
    object: u64,
    start: u64,
    end: u64,
    reused: &[(u64, u64)],
) -> Result<u64> {
    let (_, found) = read_extents(sb, state, object, start, end)?;
    remove_found(state, disk, object, start, end, reused, &found)
}

/// `remove_extents` of `found`, the extents `read_extents` found.
fn remove_found(
    state: &mut State,
    disk: &Disk,
    object: u64,
    start: u64,
    end: u64,
    reused: &[(u64, u64)],
    found: &[ExtentRun],
) -> Result<u64> {
    let mut removed = 0;
    for (logical, physical, count, unwritten) in found.iter().copied() {
        let overlap_start = logical.max(start);
        let overlap_end = (logical + count).min(end);
        if overlap_start >= overlap_end {
            continue;
        }
        txn(state).delete(
            disk,
            TreeKind::Catalog,
            &tree::numbered_key(object, tree::EXTENT, logical),
        )?;
        let physical_start = physical + overlap_start - logical;
        let count_removed = overlap_end - overlap_start;
        if reused.is_empty() {
            txn(state).retire(disk, physical_start, count_removed)?;
        } else {
            for block in physical_start..physical_start + count_removed {
                if !reused.iter().any(|(first, count)| *first <= block && block < *first + *count) {
                    txn(state).retire(disk, block, 1)?;
                }
            }
        }
        removed += overlap_end - overlap_start;
        if logical < start {
            put_raw_extent(state, disk, object, logical, physical, start - logical, unwritten)?;
        }
        if logical + count > end {
            put_raw_extent(
                state,
                disk,
                object,
                end,
                physical + (end - logical),
                logical + count - end,
                unwritten,
            )?;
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
    txn(state).put(
        disk,
        TreeKind::Catalog,
        &tree::numbered_key(object, tree::EXTENT, logical),
        &value,
    )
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
        if start + length == logical
            && first + length == physical
            && length + count <= u64::from(u32::MAX)
        {
            put_raw_extent(state, disk, object, start, first, length + count, false)?;
            return Ok((start, first, length + count, false));
        }
    }
    put_raw_extent(state, disk, object, logical, physical, count, false)?;
    Ok((logical, physical, count, false))
}

/// Set or clear the checksum slot of `unit`.
fn set_checksum(
    sb: *mut bindings::super_block,
    state: &mut State,
    disk: &Disk,
    object: u64,
    unit: u64,
    crc: Option<u32>,
) -> Result {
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

pub(crate) unsafe extern "C" fn writepages(
    mapping: *mut bindings::address_space,
    wbc: *mut bindings::writeback_control,
) -> c_int {
    // Reclaim must not re-enter this filesystem from writeback.
    let _nofs = crate::volume::NoFs::new();
    // SAFETY: The VFS passes a mapping of a referenced regular file.
    let inode = unsafe { Inode::from_raw(glue::carryfs_mapping_host(mapping)) };
    // Serialize writeback across the volume. Concurrent WB_SYNC_ALL calls can
    // hold folio locks while waiting for each other's writeback; filling a
    // unit's clean folios would then deadlock (fstests generic/127).
    let _writeback = inode.super_block().volume().writeback.lock();
    let mut writer = Writer::new(inode);
    writer.asynchronous = true;
    // SAFETY: The VFS passes a valid writeback control.
    let background = unsafe { glue::carryfs_wbc_background(wbc) };
    let mut error: c_int = 0;
    let mut folio = core::ptr::null_mut();
    loop {
        // SAFETY: `writeback_iter` returns each dirty folio locked.
        folio = unsafe { glue::carryfs_writeback_iter(mapping, wbc, folio, &mut error) };
        if folio.is_null() {
            break;
        }
        // SAFETY: As above.
        let locked = unsafe { Folio::from_raw(folio) };
        let unit = locked.pos() / BLOCK_BYTES as u64 / UNIT_BLOCKS;
        // Background writeback, which runs while a writer appends, leaves the
        // partial unit at EOF dirty: written now, it would be written again
        // whole once the append fills it. Sync, close-time, and periodic
        // writeback write it.
        let size = inode.size();
        if background && size % UNIT_BYTES as u64 != 0 && unit == size / UNIT_BYTES as u64 {
            // SAFETY: The folio is still locked; leave it dirty for later.
            unsafe {
                glue::carryfs_folio_redirty(wbc, folio);
                bindings::folio_unlock(folio);
            }
            continue;
        }
        if writer.units.last().is_some_and(|last| last.index != unit) && writer.units.len() == BATCH
        {
            // The folio may lie in the stored tail unit, which `flush` adds.
            let first = locked.first_block();
            if let Err(failure) = writer.flush(Some(first..first + locked.blocks() as u64)) {
                error = failure.to_errno();
            }
        }
        if let Err(failure) = writer.add_folio(locked) {
            // SAFETY: The folio is still locked; leave it dirty for later.
            unsafe {
                glue::carryfs_folio_redirty(wbc, folio);
                bindings::folio_unlock(folio);
            }
            error = failure.to_errno();
        }
    }
    if let Err(failure) = writer.flush(None) {
        error = failure.to_errno();
    }
    error
}

pub(crate) unsafe extern "C" fn write_begin(
    _iocb: *const bindings::kiocb,
    mapping: *mut bindings::address_space,
    pos: i64,
    len: u32,
    foliop: *mut *mut bindings::folio,
    _fsdata: *mut *mut core::ffi::c_void,
) -> c_int {
    // SAFETY: The VFS passes the mapping of a file it holds locked.
    let inode = unsafe { glue::carryfs_mapping_host(mapping) };
    // SAFETY: As above.
    let sb = unsafe { (*inode).i_sb };
    // SAFETY: As above.
    let host = unsafe { Inode::from_raw(inode) };
    let mut retried = false;
    let folio = loop {
        let size = host.size();
        if pos as u64 > size {
            zero_past_eof(host);
        }
        // SAFETY: As above.
        let folio = unsafe { glue::carryfs_write_folio(mapping, pos, len as usize) };
        if let Err(error) = kernel::error::from_err_ptr(folio) {
            return error.to_errno();
        }
        // Reserve with the folio locked: until the write dirties it, the
        // lock keeps writeback from releasing the reservation (reserve.rs).
        let (unit, tail) = (pos as u64 / UNIT_BYTES as u64, size / UNIT_BYTES as u64);
        let units = [unit, tail];
        // Writing past a partial last unit rewrites that unit too (`add_tail`).
        let units = if unit > tail && size % UNIT_BYTES as u64 != 0 {
            &units[..]
        } else {
            &units[..1]
        };
        // A write into the unit this file last reserved, still held, skips
        // the volume lock (glue.c's reserved hint).
        // SAFETY: The folio is locked, which keeps a held unit's reservation.
        let hinted = units.len() == 1
            && !volume::of(sb).faulted()
            && unsafe { glue::carryfs_reserved_hint(inode, unit) };
        let reserved = if hinted {
            Ok(())
        } else {
            let mut state = volume::of(sb).lock();
            if state.faulted {
                Err(EIO)
            } else {
                reserve::reserve(sb, &mut state, host, units).inspect(|()| {
                    if units.len() == 1 {
                        // SAFETY: Under the volume lock, which releases take.
                        unsafe { glue::carryfs_set_reserved_hint(inode, unit) };
                    }
                })
            }
        };
        match reserved {
            Ok(()) => break folio,
            Err(error) => {
                // SAFETY: Release what `carryfs_write_folio` took.
                unsafe { glue::carryfs_folio_unlock_put(folio) };
                if error != ENOSPC || retried {
                    return error.to_errno();
                }
            }
        }
        // A unit written back while it was being filled holds both its new
        // blocks and its reservation until written again. Write back dirty
        // data, which settles that, and retry once, as btrfs flushes
        // delalloc and ext4 retries allocation before reporting ENOSPC.
        retried = true;
        // The files keep their errors; the retry reports a lack of space.
        let _ = reserve::write_dirty_files(sb);
        // A file removed while close-time writeback held it has now freed
        // its space (fstests generic/102).
        // SAFETY: `sb` is the super block of a file being written; no folio
        // is held.
        unsafe { glue::carryfs_background_settle(sb) };
    };
    // Partial writes need the old contents of the whole folio. If allocation
    // falls back to a smaller folio, the write may cover it without a read.
    // SAFETY: The folio is locked and referenced.
    let covered = unsafe {
        let held = Folio::from_raw(folio);
        pos as u64 == held.pos() && len as usize >= held.blocks() * BLOCK_BYTES
    };
    // SAFETY: As above.
    if !unsafe { glue::carryfs_folio_uptodate(folio) } && !covered {
        // SAFETY: The VFS holds the file's inode and the new folio locked.
        let filled =
            unsafe { crate::file::fill_folio(Inode::from_raw(inode), Folio::from_raw(folio)) };
        if let Err(error) = filled {
            // SAFETY: Release what `carryfs_write_folio` took.
            unsafe { glue::carryfs_folio_unlock_put(folio) };
            return error.to_errno();
        }
        // SAFETY: As above.
        unsafe { glue::carryfs_folio_mark_uptodate(folio) };
    }
    // SAFETY: The VFS passes where to return the folio.
    unsafe { *foliop = folio };
    0
}

/// Free the runs a failed `publish` allocated: no record refers to them,
/// and the transaction would otherwise commit them as owned (fstests
/// generic/441).
fn release(state: &mut State, disk: &Disk, runs: &[(usize, u64, u64)], reused: &[(u64, u64)]) -> Result {
    for (_, first, count) in runs {
        if !reused.contains(&(*first, *count)) { txn(state).retire(disk, *first, *count)?; }
    }
    Ok(())
}

/// Zero the cached last folio past the size, before the size grows over
/// it: a shared mapping may have written there (fstests generic/363), in
/// any of a large folio's pages past the size. The disk needs nothing, as
/// reads stop at a unit's valid length.
fn zero_past_eof(inode: &Inode) {
    let size = inode.size();
    if size % BLOCK_BYTES as u64 == 0 {
        return;
    }
    // SAFETY: The mapping belongs to a referenced inode.
    let folio = unsafe { glue::carryfs_cached_folio(inode.mapping(), size / BLOCK_BYTES as u64) };
    if folio.is_null() {
        return;
    }
    // SAFETY: `carryfs_cached_folio` returned it locked and referenced.
    unsafe {
        glue::carryfs_folio_zero_tail(folio, size as i64);
        glue::carryfs_folio_unlock_put(folio);
    }
}

/// Change a regular file's size under the inode lock, as truncate and
/// `setattr` do.
pub(crate) fn set_size(inode: &Inode, size: u64) -> Result {
    let (sb, object, mapping) = (
        inode.super_block().as_ptr(),
        inode.object(),
        inode.mapping(),
    );
    // Write dirty pages first, so the catalog holds all data to keep.
    // SAFETY: As above.
    kernel::error::to_result(unsafe {
        bindings::filemap_write_and_wait_range(mapping, 0, i64::MAX)
    })?;
    if size > inode.size() {
        zero_past_eof(inode);
    }
    // SAFETY: As above; drops pages past a smaller size and zeroes the
    // partial last page, waiting for their writeback.
    unsafe { bindings::truncate_setsize(inode.as_ptr(), size as i64) };
    // Claimed after truncating the page cache, which waits for writebacks
    // that may be waiting for the claim.
    let old = {
        let mut state = volume::of(sb).lock();
        state.claim_exclusive(object);
        state
            .reservations
            .release_from(object, size.div_ceil(UNIT_BYTES as u64));
        read_record(sb, &state, object).map(|record| record_size(&record))
    };
    let changed = old.and_then(|old| change_size(inode, old, size).map(|()| old));
    volume::of(sb).lock().end_exclusive(object);
    let old = changed?;
    // The tail unit's valid length changes: rewrite it whole, which also
    // records the new size. Without a partial tail only the size changes.
    let tail = (size % UNIT_BYTES as u64 != 0).then_some(size / UNIT_BYTES as u64);
    let old_tail = (old % UNIT_BYTES as u64 != 0).then_some(old / UNIT_BYTES as u64);
    let rewrite = if size < old { tail } else { old_tail };
    if let (Some(unit), false) = (rewrite, size == old) {
        let mut writer = Writer::new(inode);
        writer.truncate = true;
        writer.pending(unit)?;
        writer.flush(None)?;
    }
    if size <= old {
        // Explicit truncation also releases unwritten storage past EOF.
        mutate(sb, |state, disk| {
            let first = size.div_ceil(BLOCK_BYTES as u64);
            let end = size.div_ceil(UNIT_BYTES as u64) * UNIT_BLOCKS;
            if first < end {
                let removed = remove_extents(sb, state, disk, object, first, end, &[])?;
                let mut record = read_record(sb, state, object)?;
                let allocated = le_u64(&record, ALLOCATED).checked_sub(removed).ok_or(EIO)?;
                set_u64(&mut record, ALLOCATED, allocated);
                write_record(state, disk, object, &record)?;
                inode.set_blocks(allocated);
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Shrink `inode`'s extents to `size`, or record a size without a partial
/// tail, holding its claim. The tail rewrite follows.
fn change_size(inode: &Inode, old: u64, size: u64) -> Result {
    let (sb, object) = (inode.super_block().as_ptr(), inode.object());
    if size <= old {
        // Shrink in unit-aligned steps from the end, each a consistent state.
        let keep = size.div_ceil(UNIT_BYTES as u64) * UNIT_BLOCKS;
        loop {
            let (done, allocated) = mutate(sb, |state, disk| {
                shrink_step(sb, state, disk, object, keep, size)
            })?;
            inode.set_blocks(allocated);
            if done {
                break;
            }
        }
        return Ok(());
    }
    let old_tail = (old % UNIT_BYTES as u64 != 0).then_some(old / UNIT_BYTES as u64);
    if size == old || old_tail.is_some() {
        // Nothing changes, or the tail rewrite records the new size.
        return Ok(());
    }
    mutate(sb, |state, disk| {
        let mut record = read_record(sb, state, object)?;
        set_u64(&mut record, 16, size);
        let time = now();
        set_time(&mut record, 56, time);
        set_time(&mut record, 72, time);
        write_record(state, disk, object, &record)
    })
}

/// Extent records one shrink step removes.
const SHRINK_BATCH: usize = 256;

/// Remove at most sixteen whole checksum units from an orphan. Even with
/// one extent per block this bounds the batch to 256 extent records.
pub(crate) fn remove_data_step(
    sb: *mut bindings::super_block,
    state: &mut State,
    disk: &Disk,
    object: u64,
) -> Result<bool> {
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
    let removed = remove_extents(sb, state, disk, object, first, end, &[])?;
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

/// Remove extents and checksums past `keep`. Return whether removal finished
/// and the remaining block count. Keep EOF rounded to a whole unit until the
/// tail rewrite, so every intermediate state is valid and removed units are holes.
fn shrink_step(
    sb: *mut bindings::super_block,
    state: &mut State,
    disk: &Disk,
    object: u64,
    keep: u64,
    size: u64,
) -> Result<(bool, u64)> {
    let prefix = tree::prefix(object, tree::EXTENT);
    let mut seen = 0;
    let mut batch_end = u64::MAX / 2;
    Tree::catalog(sb, state).scan(
        &tree::numbered_key(object, tree::EXTENT, keep),
        &mut |key, _| {
            if !key.starts_with(&prefix) {
                return Ok(false);
            }
            if seen == SHRINK_BATCH {
                batch_end = be_u64(key, 9) / UNIT_BLOCKS * UNIT_BLOCKS;
                return Ok(false);
            }
            seen += 1;
            Ok(true)
        },
    )?;
    let done = batch_end == u64::MAX / 2;
    let batch_end = batch_end.max(keep + UNIT_BLOCKS);
    let removed = remove_extents(sb, state, disk, object, keep, batch_end, &[])?;
    clear_checksums(
        sb,
        state,
        disk,
        object,
        keep / UNIT_BLOCKS,
        batch_end / UNIT_BLOCKS,
    )?;
    let mut record = read_record(sb, state, object)?;
    if done {
        let whole_units = size.div_ceil(UNIT_BYTES as u64) * UNIT_BYTES as u64;
        let current = record_size(&record);
        set_u64(&mut record, 16, current.min(whole_units));
    }
    let allocated = le_u64(&record, ALLOCATED).saturating_sub(removed);
    set_u64(&mut record, ALLOCATED, allocated);
    let time = now();
    set_time(&mut record, 56, time);
    set_time(&mut record, 72, time);
    write_record(state, disk, object, &record)?;
    Ok((done, allocated))
}

/// Clear the checksum slots of units `first..end`, dropping emptied groups.
fn clear_checksums(
    sb: *mut bindings::super_block,
    state: &mut State,
    disk: &Disk,
    object: u64,
    first: u64,
    end: u64,
) -> Result {
    let prefix = tree::prefix(object, tree::CHECKSUMS);
    let mut groups: KVec<u64> = KVec::new();
    Tree::catalog(sb, state).scan(
        &tree::numbered_key(object, tree::CHECKSUMS, first / 256),
        &mut |key, _| {
            let group = be_u64(key, 9);
            if !key.starts_with(&prefix) || group * 256 >= end {
                return Ok(false);
            }
            groups.push(group, GFP_KERNEL)?;
            Ok(true)
        },
    )?;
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
            if checksum_slot(&full[..], slot as usize)
                .ok()
                .flatten()
                .is_some()
            {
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

/// Wait for enough space to map every hole of the units covering
/// `offset..end`, or fail with ENOSPC.
fn make_space_for_range(inode: &Inode, offset: u64, end: u64) -> Result {
    let sb = inode.super_block().as_ptr();
    let mut state = volume::of(sb).lock();
    if state.faulted { return Err(EIO); }
    let mut first = offset / UNIT_BYTES as u64 * UNIT_BLOCKS;
    let last = end.div_ceil(UNIT_BYTES as u64) * UNIT_BLOCKS;
    let mut wanted = 0;
    while first < last {
        let next = last.min(first + ALLOCATION_GROUP_BLOCKS);
        wanted += next - first - mapped_blocks(sb, &state, inode.object(), first, next)?;
        if wanted > state.root.blocks { return Err(ENOSPC); }
        first = next;
    }
    reserve::make_space(sb, &mut state, wanted)
}

#[no_mangle]
unsafe extern "C" fn carryfs_preallocate(raw: *mut bindings::inode, offset: u64, length: u64, keep_size: bool) -> c_int {
    // SAFETY: The C caller holds the referenced inode locked.
    let inode = unsafe { Inode::from_raw(raw) };
    let result = (|| -> Result {
        let end = offset.checked_add(length).filter(|end| *end <= i64::MAX as u64).ok_or(EFBIG)?;
        let sb = inode.super_block().as_ptr();
        make_space_for_range(inode, offset, end)?;
        let mut index = offset / UNIT_BYTES as u64;
        while index <= (end - 1) / UNIT_BYTES as u64 {
            let mapped = mutate(sb, |state, disk| {
                let first = index * UNIT_BLOCKS;
                let mut present = [false; UNIT_BLOCKS as usize];
                let prefix = tree::prefix(inode.object(), tree::EXTENT);
                let catalog = Tree::catalog(sb, state);
                let mut mark = |key: &[u8], value: &[u8]| -> Result {
                    if key.starts_with(&prefix) {
                        let logical = be_u64(key, 9);
                        let end = logical + (le_u64(value, 8) & u64::from(u32::MAX));
                        for block in logical.max(first)..end.min(first + UNIT_BLOCKS) { present[(block - first) as usize] = true; }
                    }
                    Ok(())
                };
                catalog.floor(&tree::numbered_key(inode.object(), tree::EXTENT, first), &mut mark)?;
                catalog.scan(&tree::numbered_key(inode.object(), tree::EXTENT, first + 1), &mut |key, value| {
                    if !key.starts_with(&prefix) || be_u64(key, 9) >= first + UNIT_BLOCKS { return Ok(false); }
                    mark(key, value)?;
                    Ok(true)
                })?;
                let wanted = present.iter().filter(|present| !**present).count() as u64;
                if reserve::available(state) < wanted + WRITE_HEADROOM { return Ok(false); }
                let mut record = read_record(sb, state, inode.object())?;
                let allocated = le_u64(&record, ALLOCATED) + wanted;
                let mut index = 0;
                while index < present.len() {
                    if present[index] { index += 1; continue; }
                    let count = present[index..].iter().take_while(|present| !**present).count() as u64;
                    let (physical, count) = txn(state).allocate_data(disk, count)?;
                    put_raw_extent(state, disk, inode.object(), first + index as u64, physical, count, true)?;
                    index += count as usize;
                }
                set_u64(&mut record, ALLOCATED, allocated);
                set_time(&mut record, 72, now());
                write_record(state, disk, inode.object(), &record)?;
                inode.set_blocks(allocated);
                crate::inode::refresh_times(inode, state)?;
                Ok(true)
            })?;
            if mapped {
                index += 1;
            } else {
                // Another file took the space meanwhile. Reclaiming deleted
                // data may still make enough (fstests generic/371).
                make_space_for_range(inode, index * UNIT_BYTES as u64, end)?;
            }
        }
        // EOF moves only once the whole range is reserved.
        if !keep_size && end > inode.size() { set_size(inode, end)?; }
        Ok(())
    })();
    match result { Ok(()) => 0, Err(error) => error.to_errno() }
}

/// The C caller flushes and invalidates the touched cache units under the
/// inode and mapping-invalidation locks before changing their mappings.
#[no_mangle]
unsafe extern "C" fn carryfs_punch_hole(
    raw: *mut bindings::inode,
    offset: u64,
    length: u64,
) -> c_int {
    // SAFETY: glue.c holds the inode referenced and locked.
    let inode = unsafe { Inode::from_raw(raw) };
    match punch_hole(inode, offset, length) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

fn punch_hole(inode: &Inode, offset: u64, length: u64) -> Result {
    let sb = inode.super_block().as_ptr();
    let object = inode.object();
    let end = offset.checked_add(length).ok_or(EFBIG)?;
    if offset >= end {
        return Ok(());
    }
    let mut index = offset / UNIT_BYTES as u64;
    while index <= (end - 1) / UNIT_BYTES as u64 {
        let first = index * UNIT_BLOCKS;
        let next = {
            let state = volume::of(sb).lock();
            let prefix = tree::prefix(object, tree::EXTENT);
            let key = tree::numbered_key(object, tree::EXTENT, first);
            let covering = Tree::catalog(sb, &state)
                .floor(&key, |key, value| {
                    let logical = be_u64(key, 9);
                    let count = le_u64(value, 8) & u64::from(u32::MAX);
                    Ok(key.starts_with(&prefix) && logical <= first && first - logical < count)
                })?
                .unwrap_or(false);
            let mut next = if covering { Some(index) } else { None };
            if next.is_none() {
                Tree::catalog(sb, &state).scan(&key, &mut |key, _| {
                    if key.starts_with(&prefix) {
                        let unit = be_u64(key, 9) / UNIT_BLOCKS;
                        if unit <= (end - 1) / UNIT_BYTES as u64 {
                            next = Some(unit);
                        }
                    }
                    Ok(false)
                })?;
            }
            next
        };
        let Some(next) = next else {
            break;
        };
        index = next;
        let start = index * UNIT_BYTES as u64;
        let until = (start + UNIT_BYTES as u64).min(inode.size().max(start));
        let from = offset.max(start);
        let to = end.min(until);
        if from == start && (end >= start + UNIT_BYTES as u64 || (end >= inode.size() && until > start)) {
            volume::of(sb).lock().claim_exclusive(object);
            let result = mutate(sb, |state, disk| {
                let first = index * UNIT_BLOCKS;
                // Written blocks end at EOF; keep reservations past the punched range.
                let last = (first + UNIT_BLOCKS).min(end.div_ceil(BLOCK_BYTES as u64));
                let removed = remove_extents(sb, state, disk, object, first, last, &[])?;
                clear_checksums(sb, state, disk, object, index, index + 1)?;
                let mut record = read_record(sb, state, object)?;
                let allocated = le_u64(&record, ALLOCATED).checked_sub(removed).ok_or(EIO)?;
                set_u64(&mut record, ALLOCATED, allocated);
                let time = now();
                set_time(&mut record, 56, time);
                set_time(&mut record, 72, time);
                write_record(state, disk, object, &record)?;
                inode.set_blocks(allocated);
                crate::inode::refresh_times(inode, state)
            });
            volume::of(sb).lock().end_exclusive(object);
            result?;
        } else if start < inode.size() && from < to {
            let backed = {
                let state = volume::of(sb).lock();
                Tree::catalog(sb, &state)
                    .get(
                        &tree::numbered_key(object, tree::CHECKSUMS, index / 256),
                        |group| checksum_slot(group, (index % 256) as usize).map_err(errno),
                    )?
                    .flatten()
                    .is_some()
            };
            if !backed {
                index += 1;
                continue;
            }
            let mut writer = Writer::new(inode);
            writer.pending(index)?;
            writer.fill(&None)?;
            for (slot, page) in writer.units[0].pages.iter().enumerate() {
                let block = start + (slot * BLOCK_BYTES) as u64;
                let low = from.max(block);
                let high = to.min(block + BLOCK_BYTES as u64);
                if low < high {
                    page_bytes(page)[(low - block) as usize..(high - block) as usize].fill(0);
                }
            }
            writer.flush(None)?;
        }
        index += 1;
    }
    // A punch updates the times even where it found only holes, and the
    // partial-unit writer keeps the inode's existing ones.
    mutate(sb, |state, disk| {
        let mut record = read_record(sb, state, object)?;
        let time = now();
        set_time(&mut record, 56, time);
        set_time(&mut record, 72, time);
        write_record(state, disk, object, &record)?;
        crate::inode::refresh_times(inode, state)
    })
}

pub(crate) unsafe extern "C" fn fsync(
    file: *mut bindings::file,
    start: i64,
    end: i64,
    _datasync: c_int,
) -> c_int {
    // SAFETY: The VFS passes an open file of this filesystem.
    let status = unsafe { bindings::file_write_and_wait_range(file, start, end) };
    if status != 0 {
        return status;
    }
    // SAFETY: As above.
    let sb = unsafe { (*(*file).f_inode).i_sb };
    let volume = volume::of(sb);
    if !volume.writable {
        return 0;
    }
    {
        let state = volume.lock();
        if state.faulted {
            return EIO.to_errno();
        }
        if state.txn.is_none() {
            return 0;
        }
    }
    // Write back all dirty files before the volume-wide commit so subsequent
    // fsyncs can share this publication.
    if let Err(error) = reserve::write_dirty_files(sb) {
        return error.to_errno();
    }
    match commit::commit(sb, &mut volume.lock()) {
        Ok(()) => 0,
        Err(error) => error.to_errno(),
    }
}

pub(crate) unsafe extern "C" fn write_end(
    iocb: *const bindings::kiocb,
    mapping: *mut bindings::address_space,
    pos: i64,
    len: u32,
    copied: u32,
    folio: *mut bindings::folio,
    fsdata: *mut core::ffi::c_void,
) -> c_int {
    // SAFETY: The VFS passes what `write_begin` returned.
    unsafe { glue::carryfs_write_end(iocb, mapping, pos, len, copied, folio, fsdata) }
}
