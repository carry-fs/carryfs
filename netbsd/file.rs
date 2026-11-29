// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Regular-file reads for `VOP_STRATEGY`. Each vnode maps onto itself in
//! `VOP_BMAP`, so genfs hands the strategy routine logical byte ranges of
//! the file; reads verify every 64 KiB checksum unit they touch before any
//! of its bytes reach the page cache (FORMAT.md section 5).

use core::ffi::c_int;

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

/// The stored checksum of `object`'s `unit`, or `None` for a hole.
pub(crate) fn checksum(sb: *mut super_block, state: &State, object: u64, unit: u64) -> Result<Option<u32>> {
    let key = tree::numbered_key(object, tree::CHECKSUMS, unit / 256);
    let slot = (unit % 256) as usize;
    Ok(Tree::catalog(sb, state)
        .get(&key, |group| checksum_slot(group, slot).map_err(errno))?
        .flatten())
}

/// The physical block of `object`'s logical `block`, how many blocks after
/// it stay contiguous in its extent, and whether the extent is unwritten.
fn map(sb: *mut super_block, state: &State, object: u64, block: u64) -> Result<(u64, u64, bool)> {
    let key = tree::numbered_key(object, tree::EXTENT, block);
    let found = Tree::catalog(sb, state).floor(&key, |found, value| {
        let owner = found.get(..9) == Some(&tree::prefix(object, tree::EXTENT)[..]);
        let start = tree::be_u64(found, 9);
        let count = le_u64(value, 8) & u64::from(u32::MAX);
        Ok((owner && block >= start && block - start < count).then(|| {
            (
                le_u64(value, 0) + (block - start),
                count - (block - start),
                le_u64(value, 8) >> 32 != 0,
            )
        }))
    })?;
    found.flatten().ok_or_else(|| {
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
fn locate(sb: *mut super_block, state: &State, object: u64, size: u64, index: u64) -> Result<Option<Located>> {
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

/// Read each unit into its 64 KiB destination, whose bytes past the unit's
/// blocks and in unwritten runs the caller zeroed, then verify them.
fn fetch(sb: *mut super_block, uuid: &[u8; 16], object: u64, units: &[(&Located, *mut u8)]) -> Result {
    let mut runs: KVec<Run> = KVec::new();
    for (unit, base) in units.iter().copied() {
        let mut done = 0;
        for (physical, run) in unit.runs.iter().copied() {
            if physical != 0 {
                runs.push(
                    Run {
                        block: physical,
                        count: run as u32,
                        // SAFETY: Within the unit's 64 KiB at `base`.
                        data: unsafe { base.add(done * BLOCK_BYTES) },
                    },
                    GFP_KERNEL,
                )?;
            }
            done += run;
        }
    }
    // SAFETY: Each run points into a live destination of the caller's.
    if unsafe { carryfs_read_runs(sb, runs.as_ptr(), runs.len() as u32) } != 0 {
        pr_err!("read error in object {object}\n");
        return Err(EIO);
    }
    for (unit, base) in units.iter().copied() {
        // SAFETY: As above; the reads completed.
        let bytes = unsafe { core::slice::from_raw_parts(base, unit.valid) };
        let mut crc = DataUnitCrc::new(uuid, object, unit.index, unit.valid).map_err(errno)?;
        crc.update(bytes);
        if crc.finish().map_err(errno)? != unit.expected {
            pr_err!("data checksum mismatch in object {object} unit {}\n", unit.index);
            return Err(EIO);
        }
    }
    Ok(())
}

/// Read and verify unit `index` of `object`, whose stored size is `size`,
/// into `out`, 64 KiB; a hole and bytes past the valid ones read as zeros.
pub(crate) fn read_unit(
    sb: *mut super_block,
    state: &State,
    object: u64,
    size: u64,
    index: u64,
    out: &mut [u8],
) -> Result {
    out.fill(0);
    if let Some(unit) = locate(sb, state, object, size, index)? {
        fetch(sb, &state.root.uuid, object, &[(&unit, out.as_mut_ptr())])?;
    }
    Ok(())
}

/// `VOP_STRATEGY` read: fill `len` bytes at `data` with `object`'s bytes
/// from `offset`, which genfs aligns to pages.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_read(
    sb: *mut super_block,
    object: u64,
    offset: u64,
    len: usize,
    data: *mut u8,
) -> c_int {
    // SAFETY: glue.c passes the buffer's mapped pages.
    let out = unsafe { core::slice::from_raw_parts_mut(data, len) };
    status(read(sb, object, offset, out))
}

fn read(sb: *mut super_block, object: u64, offset: u64, out: &mut [u8]) -> Result {
    if out.is_empty() {
        return Ok(());
    }
    let unit_bytes = UNIT_BYTES as u64;
    let end = offset.checked_add(out.len() as u64).ok_or(EINVAL)?;
    let volume = volume::of(sb);
    let state = volume.lock();
    let size = le_u64(&namei::read_record(sb, &state, object)?, 16);
    let uuid = state.root.uuid;
    // Units, and where each lands: in place when the request holds its
    // blocks whole, or else in its own 64 KiB of the bounce buffer.
    let mut units: KVec<(Located, Option<usize>)> = KVec::new();
    let mut bounces = 0;
    for index in offset / unit_bytes..end.div_ceil(unit_bytes) {
        let Some(unit) = locate(sb, &state, object, size, index)? else {
            continue;
        };
        let start = index * unit_bytes;
        let held = start + (unit.valid.div_ceil(BLOCK_BYTES) * BLOCK_BYTES) as u64;
        let direct = (start >= offset && held <= end).then(|| (start - offset) as usize);
        if direct.is_none() {
            bounces += 1;
        }
        units.push((unit, direct), GFP_KERNEL)?;
    }
    // Writable mounts hold the lock through the reads, so that no commit
    // reclaims and reuses a block being read.
    let held = volume.writable.then_some(state);

    let mut bounce: KVec<u8> = KVec::new();
    bounce.resize(bounces * UNIT_BYTES, 0, GFP_KERNEL)?;
    // Zero what no unit fills: holes, and space past each unit's blocks.
    out.fill(0);
    let mut targets: KVec<(&Located, *mut u8)> = KVec::new();
    let mut next = 0;
    for (unit, direct) in units.iter() {
        let base = match direct {
            Some(at) => out[*at..].as_mut_ptr(),
            None => {
                next += 1;
                bounce[(next - 1) * UNIT_BYTES..].as_mut_ptr()
            }
        };
        targets.push((unit, base), GFP_KERNEL)?;
    }
    let fetched = fetch(sb, &uuid, object, &targets);
    drop(held);
    fetched?;

    // Copy the requested part of each bounced unit.
    let mut next = 0;
    for (unit, direct) in units.iter() {
        if direct.is_some() {
            continue;
        }
        let at = next * UNIT_BYTES;
        next += 1;
        let start = unit.index * unit_bytes;
        let from = offset.max(start);
        let to = end.min(start + unit.valid as u64);
        if from < to {
            let source = &bounce[at + (from - start) as usize..at + (to - start) as usize];
            out[(from - offset) as usize..(to - offset) as usize].copy_from_slice(source);
        }
    }
    Ok(())
}
