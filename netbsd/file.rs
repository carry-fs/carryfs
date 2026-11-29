// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Regular-file reads for `VOP_STRATEGY`. Each vnode maps onto itself in
//! `VOP_BMAP`, so genfs hands the strategy routine logical byte ranges of
//! the file; reads verify every 64 KiB checksum unit they touch before any
//! of its bytes reach the page cache (FORMAT.md section 5).

use core::ffi::{c_int, c_void};

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::ondisk::crc::{DataUnitCrc, UNIT_BYTES};
use crate::ondisk::error::Error as Encoding;
use crate::ondisk::format::{checksum_slot, BLOCK_BYTES};
use crate::tree::{self, le_u64, Tree};
use crate::volume::{self, State};
use crate::{corrupt, errno, namei, status};

pub(crate) const UNIT_BLOCKS: u64 = (UNIT_BYTES / BLOCK_BYTES) as u64;

/// One device transfer for `carryfs_read_runs`: `count` blocks at `block`.
#[repr(C)]
pub(crate) struct Run {
    pub(crate) block: u64,
    pub(crate) count: u32,
    pub(crate) data: *mut u8,
}

unsafe extern "C" {
    /// Read every run, at once, and wait for all; an errno.
    pub(crate) fn carryfs_read_runs(sb: *mut super_block, runs: *const Run, count: u32) -> c_int;
    /// Write every run, at once, and wait for all; an errno.
    pub(crate) fn carryfs_write_runs(sb: *mut super_block, runs: *const Run, count: u32) -> c_int;
}

/// Bytes of unit `index` within a file of `size` bytes.
pub(crate) fn unit_valid(size: u64, index: u64) -> usize {
    size.saturating_sub(index * UNIT_BYTES as u64)
        .min(UNIT_BYTES as u64) as usize
}

/// Blocks unit `index` needs within a file of `size` bytes.
pub(crate) fn unit_blocks(size: u64, index: u64) -> u64 {
    unit_valid(size, index).div_ceil(BLOCK_BYTES) as u64
}

/// The extent and checksum group a read last looked up, for the state its
/// stamp names: a sequential read finds both again for most units, which
/// spares it two catalog searches each.
#[derive(Default)]
pub(crate) struct MapCache {
    stamp: (u64, u64),
    object: u64,
    /// Logical start, physical start, count, and whether unwritten.
    extent: Option<(u64, u64, u64, bool)>,
    /// Group index and stored value, empty for a group with no record.
    group: Option<(u64, KVec<u8>)>,
}

impl MapCache {
    /// Forget everything unless it was found in `stamp`'s state for `object`.
    fn check(&mut self, stamp: (u64, u64), object: u64) {
        if (self.stamp, self.object) != (stamp, object) {
            *self = Self {
                stamp,
                object,
                ..Default::default()
            };
        }
    }
}

/// The stored checksum of `object`'s `unit`, or `None` for a hole.
pub(crate) fn checksum(sb: *mut super_block, state: &mut State, object: u64, unit: u64) -> Result<Option<u32>> {
    let (group, slot) = (unit / 256, (unit % 256) as usize);
    state.map.check(state.stamp(), object);
    if let Some((cached, value)) = &state.map.group {
        if *cached == group {
            return if value.is_empty() {
                Ok(None)
            } else {
                checksum_slot(value, slot).map_err(errno)
            };
        }
    }
    let key = tree::numbered_key(object, tree::CHECKSUMS, group);
    let mut value = KVec::new();
    Tree::catalog(sb, state).get(&key, |found| tree::append(&mut value, found))?;
    let crc = if value.is_empty() {
        None
    } else {
        checksum_slot(&value, slot).map_err(errno)?
    };
    state.map.group = Some((group, value));
    Ok(crc)
}

/// The physical block of `object`'s logical `block`, how many blocks after
/// it stay contiguous in its extent, and whether the extent is unwritten.
fn map(sb: *mut super_block, state: &mut State, object: u64, block: u64) -> Result<(u64, u64, bool)> {
    state.map.check(state.stamp(), object);
    let within = |(start, physical, count, unwritten): (u64, u64, u64, bool)| {
        (block >= start && block - start < count)
            .then(|| (physical + (block - start), count - (block - start), unwritten))
    };
    if let Some(found) = state.map.extent.and_then(within) {
        return Ok(found);
    }
    let key = tree::numbered_key(object, tree::EXTENT, block);
    let extent = Tree::catalog(sb, state)
        .floor(&key, |found, value| {
            let owner = found.get(..9) == Some(&tree::prefix(object, tree::EXTENT)[..]);
            Ok(owner.then(|| {
                (
                    tree::be_u64(found, 9),
                    le_u64(value, 0),
                    le_u64(value, 8) & u64::from(u32::MAX),
                    le_u64(value, 8) >> 32 != 0,
                )
            }))
        })?
        .flatten();
    state.map.extent = extent;
    extent.and_then(within).ok_or_else(|| {
        corrupt(
            state.root.catalog.block,
            Encoding::Corrupt("backed checksum unit has unmapped blocks"),
        )
    })
}

/// A backed unit to read: its valid bytes, checksum, and blocks' runs as
/// (physical block, or 0 for unwritten storage, and length).
pub(crate) struct Located {
    index: u64,
    valid: usize,
    expected: u32,
    runs: KVec<(u64, usize)>,
}

/// Where unit `index` of a file whose stored size is `size` is, or `None`
/// for a hole.
fn locate(sb: *mut super_block, state: &mut State, object: u64, size: u64, index: u64) -> Result<Option<Located>> {
    let valid = unit_valid(size, index);
    let expected = if valid == 0 { None } else { checksum(sb, state, object, index)? };
    let Some(expected) = expected else {
        return Ok(None);
    };
    let blocks = valid.div_ceil(BLOCK_BYTES);
    let mut runs = KVec::new();
    let mut done = 0;
    while done < blocks {
        let (physical, run, unwritten) = map(sb, state, object, index * UNIT_BLOCKS + done as u64)?;
        let run = (run as usize).min(blocks - done);
        runs.push((if unwritten { 0 } else { physical }, run), GFP_KERNEL)?;
        done += run;
    }
    Ok(Some(Located {
        index,
        valid,
        expected,
        runs,
    }))
}

/// Read and verify unit `index` of `object`, whose stored size is `size`,
/// into `out`, 64 KiB, waiting; a hole and bytes past the valid ones read
/// as zeros. The caller holds the volume lock, so no commit reclaims the
/// blocks meanwhile.
pub(crate) fn read_unit(
    sb: *mut super_block,
    state: &mut State,
    object: u64,
    size: u64,
    index: u64,
    out: &mut [u8],
) -> Result {
    out.fill(0);
    let Some(unit) = locate(sb, state, object, size, index)? else {
        return Ok(());
    };
    let mut runs: KVec<Run> = KVec::new();
    let mut done = 0;
    for (physical, run) in unit.runs.iter().copied() {
        if physical != 0 {
            runs.push(
                Run {
                    block: physical,
                    count: run as u32,
                    data: out[done * BLOCK_BYTES..].as_mut_ptr(),
                },
                GFP_KERNEL,
            )?;
        }
        done += run;
    }
    // SAFETY: Each run points into `out`, which outlives the call.
    if unsafe { carryfs_read_runs(sb, runs.as_ptr(), runs.len() as u32) } != 0 {
        pr_err!("read error in object {object}\n");
        return Err(EIO);
    }
    verify(&state.root.uuid, object, &unit, &out[..unit.valid])
}

unsafe extern "C" {
    /// Issue `count` device reads at once; `carryfs_rust_read_done(job)`
    /// runs once all complete, then glue.c ends `bp`.
    fn carryfs_read_async(sb: *mut super_block, runs: *const Run, count: u32, job: *mut c_void, bp: *mut Buf);
    fn carryfs_reads_begin(sb: *mut super_block);
    fn carryfs_reads_end(sb: *mut super_block);
}

/// A file read buffer, `struct buf`, opaque here.
#[repr(C)]
pub(crate) struct Buf {
    _opaque: [u8; 0],
}

/// A strategy read in flight: where its units land and what to check.
struct Job {
    uuid: [u8; 16],
    object: u64,
    offset: u64,
    end: u64,
    out: *mut u8,
    /// Each unit, read in place at an offset of `out`, or else into its
    /// 64 KiB of `bounce`.
    units: KVec<(Located, Option<usize>)>,
    bounce: KVec<u8>,
}

impl Job {
    /// Verify the read units and copy the requested part of each bounced
    /// one out.
    fn finish(&mut self) -> Result {
        let mut next = 0;
        for (unit, direct) in self.units.iter() {
            let bytes: &[u8] = match direct {
                // SAFETY: The file buffer, which glue.c keeps until the
                // job ends, holds the unit's bytes at `at`.
                Some(at) => unsafe { core::slice::from_raw_parts(self.out.add(*at), unit.valid) },
                None => {
                    next += 1;
                    &self.bounce[(next - 1) * UNIT_BYTES..(next - 1) * UNIT_BYTES + unit.valid]
                }
            };
            verify(&self.uuid, self.object, unit, bytes)?;
            if direct.is_none() {
                let start = unit.index * UNIT_BYTES as u64;
                let (from, to) = (self.offset.max(start), self.end.min(start + unit.valid as u64));
                if from < to {
                    // SAFETY: As above; `from..to` lies within the request.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            bytes[(from - start) as usize..].as_ptr(),
                            self.out.add((from - self.offset) as usize),
                            (to - from) as usize,
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

/// Check one unit's valid bytes against its stored checksum.
fn verify(uuid: &[u8; 16], object: u64, unit: &Located, bytes: &[u8]) -> Result {
    let mut crc = DataUnitCrc::new(uuid, object, unit.index, unit.valid).map_err(errno)?;
    crc.update(bytes);
    if crc.finish().map_err(errno)? != unit.expected {
        pr_err!("data checksum mismatch in object {object} unit {}\n", unit.index);
        return Err(EIO);
    }
    Ok(())
}

/// `VOP_STRATEGY` read: fill `len` bytes at `data`, `bp`'s, with
/// `object`'s bytes from `offset`, which genfs aligns to pages. Units that
/// wait in `write::Pending` are copied now; the rest are read from disk
/// without waiting, setting `started`, and `carryfs_rust_read_done`
/// verifies them when the transfers complete.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_read(
    sb: *mut super_block,
    object: u64,
    offset: u64,
    len: usize,
    data: *mut u8,
    bp: *mut Buf,
    started: *mut bool,
) -> c_int {
    // SAFETY: glue.c passes the buffer's mapped pages and its result.
    let (out, started) = unsafe { (core::slice::from_raw_parts_mut(data, len), &mut *started) };
    status(read(sb, object, offset, out, bp, started))
}

fn read(sb: *mut super_block, object: u64, offset: u64, out: &mut [u8], bp: *mut Buf, started: &mut bool) -> Result {
    if out.is_empty() {
        return Ok(());
    }
    let unit_bytes = UNIT_BYTES as u64;
    let end = offset.checked_add(out.len() as u64).ok_or(EINVAL)?;
    // Zero only what no transfer or copy fills: zeroing the whole request
    // first cost the reader nearly half its time on cold pages.
    let zero = |out: &mut [u8], from: u64, to: u64| {
        let (from, to) = (from.max(offset), to.min(end));
        if from < to {
            out[(from - offset) as usize..(to - offset) as usize].fill(0);
        }
    };
    let mut job = KBox::new(
        Job {
            uuid: [0; 16],
            object,
            offset,
            end,
            out: out.as_mut_ptr(),
            units: KVec::new(),
            bounce: KVec::new(),
        },
        GFP_KERNEL,
    )?;
    {
        let mut state = volume::of(sb).lock();
        let size = le_u64(&namei::read_record(sb, &state, object)?, 16);
        job.uuid = state.root.uuid;
        let mut bounces = 0;
        for index in offset / unit_bytes..end.div_ceil(unit_bytes) {
            let start = index * unit_bytes;
            if let Some(pending) = state.pending.unit(object, index) {
                let (from, to) = (offset.max(start), end.min(start + unit_bytes));
                out[(from - offset) as usize..(to - offset) as usize]
                    .copy_from_slice(&pending[(from - start) as usize..(to - start) as usize]);
                continue;
            }
            let Some(unit) = locate(sb, &mut state, object, size, index)? else {
                zero(out, start, start + unit_bytes);
                continue;
            };
            let held = start + (unit.valid.div_ceil(BLOCK_BYTES) * BLOCK_BYTES) as u64;
            let direct = (start >= offset && held <= end).then(|| (start - offset) as usize);
            if direct.is_none() {
                bounces += 1;
                // `finish` copies the valid bytes out of the bounce buffer.
                zero(out, start + unit.valid as u64, start + unit_bytes);
            } else {
                zero(out, held, start + unit_bytes);
            }
            job.units.push((unit, direct), GFP_KERNEL)?;
        }
        if job.units.is_empty() {
            return Ok(());
        }
        job.bounce.resize(bounces * UNIT_BYTES, 0, GFP_KERNEL)?;
        // Counted before the lock drops: a commit waits for the read.
        // SAFETY: `sb` is the mounted volume's.
        unsafe { carryfs_reads_begin(sb) };
    }
    let mut runs: KVec<Run> = KVec::new();
    let mut next = 0;
    let bounce = job.bounce.as_mut_ptr();
    for (unit, direct) in job.units.iter() {
        let base = match direct {
            // SAFETY: Within `out`, which the direct unit's blocks fit.
            Some(at) => unsafe { job.out.add(*at) },
            None => {
                next += 1;
                // SAFETY: `bounce` holds 64 KiB per bounced unit.
                unsafe { bounce.add((next - 1) * UNIT_BYTES) }
            }
        };
        let mut done = 0;
        for (physical, run) in unit.runs.iter().copied() {
            if physical == 0 && direct.is_some() {
                // Unwritten blocks read as zeros; the bounce buffer starts so.
                // SAFETY: Within the unit's 64 KiB at `base`, inside `out`.
                unsafe { core::ptr::write_bytes(base.add(done * BLOCK_BYTES), 0, run * BLOCK_BYTES) };
            }
            if physical != 0 {
                let pushed = runs.push(
                    Run {
                        block: physical,
                        count: run as u32,
                        // SAFETY: Within the unit's 64 KiB at `base`.
                        data: unsafe { base.add(done * BLOCK_BYTES) },
                    },
                    GFP_KERNEL,
                );
                if let Err(error) = pushed {
                    // SAFETY: Begun above.
                    unsafe { carryfs_reads_end(sb) };
                    return Err(error);
                }
            }
            done += run;
        }
    }
    if runs.is_empty() {
        // Unwritten storage only: zeros, but still checked.
        let result = job.finish();
        // SAFETY: Begun above.
        unsafe { carryfs_reads_end(sb) };
        return result;
    }
    *started = true;
    // SAFETY: The runs point into the request's buffer and the job's
    // bounce buffer; the job lives until `carryfs_rust_read_done`.
    unsafe {
        carryfs_read_async(sb, runs.as_ptr(), runs.len() as u32, KBox::into_raw(job).cast(), bp);
    }
    Ok(())
}

/// The completion of a read `carryfs_rust_read` started, on glue.c's
/// workqueue: verify it, given the transfers' `error`.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_read_done(sb: *mut super_block, job: *mut c_void, error: c_int) -> c_int {
    // SAFETY: `read` leaked the job for this call.
    let mut job = unsafe { KBox::from_raw(job.cast::<Job>()) };
    let result = if error != 0 {
        pr_err!("read error in object {}\n", job.object);
        Err(EIO)
    } else {
        job.finish()
    };
    // SAFETY: `read` began it.
    unsafe { carryfs_reads_end(sb) };
    status(result)
}
