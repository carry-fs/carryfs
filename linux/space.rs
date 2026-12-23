// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Allocation within a transaction (FORMAT.md section 6).
//!
//! Allocate only blocks free in both the committed and current bitmaps.
//! The current bitmap excludes new allocations. The committed bitmap prevents
//! reuse of committed blocks retired or reclaimed in this transaction.

use kernel::prelude::*;

use crate::commit::implicit_bitmap;
use crate::edit::{Disk, Txn};
use crate::ondisk::format::{TreeKind, ALLOCATION_GROUP_BLOCKS};
use crate::tree::{Link, Tree};

const BITMAP: usize = 2048;
/// Retired blocks one commit reclaims at most: 256 MiB.
const RECLAIM_BLOCKS: u64 = 65_536;

/// One allocation group a transaction touched.
pub(crate) struct Group {
    index: u64,
    committed: KBox<[u8; BITMAP]>,
    current: KBox<[u8; BITMAP]>,
}

fn bit(bitmap: &[u8; BITMAP], block: u64) -> bool {
    let bit = (block % ALLOCATION_GROUP_BLOCKS) as usize;
    bitmap[bit / 8] & (1 << (bit % 8)) != 0
}

fn set_bit(bitmap: &mut [u8; BITMAP], block: u64, value: bool) {
    let bit = (block % ALLOCATION_GROUP_BLOCKS) as usize;
    if value {
        bitmap[bit / 8] |= 1 << (bit % 8);
    } else {
        bitmap[bit / 8] &= !(1 << (bit % 8));
    }
}

/// The group after `index` of `groups`, wrapping. A remainder by a runtime
/// divisor would add a division-by-zero panic path, which objtool does not
/// know never returns.
fn next_group(index: u64, groups: u64) -> u64 {
    if index + 1 >= groups {
        0
    } else {
        index + 1
    }
}

impl Group {
    fn free(&self, block: u64) -> bool {
        !bit(&self.committed, block) && !bit(&self.current, block)
    }
}

impl Txn {
    /// The touched group `index`, read from the committed allocation tree
    /// on first use.
    fn group(&mut self, disk: &Disk, index: u64) -> Result<usize> {
        if let Some(position) = self.groups.iter().position(|group| group.index == index) {
            return Ok(position);
        }
        let mut committed = KBox::new([0u8; BITMAP], GFP_KERNEL)?;
        let tree = Tree {
            sb: disk.sb,
            uuid: disk.uuid,
            blocks: disk.blocks,
            kind: TreeKind::Allocation,
            root: Link::Disk(self.committed_allocation),
            generation: disk.generation,
            drafts: &[],
        };
        let stored = tree.get(&index.to_be_bytes(), |value| {
            committed.copy_from_slice(value.get(..BITMAP).ok_or(EIO)?);
            Ok(())
        })?;
        if stored.is_none() {
            implicit_bitmap(index, disk.blocks, &mut committed);
        }
        let mut current = KBox::new([0u8; BITMAP], GFP_KERNEL)?;
        current.copy_from_slice(&committed[..]);
        self.groups.push(
            Group {
                index,
                committed,
                current,
            },
            GFP_KERNEL,
        )?;
        Ok(self.groups.len() - 1)
    }

    /// Set or clear the current allocation bits of `blocks`.
    pub(crate) fn set_allocation(&mut self, disk: &Disk, blocks: &[u64], value: bool) -> Result {
        let mut cached: Option<(u64, usize)> = None;
        for &block in blocks {
            let group_index = block / ALLOCATION_GROUP_BLOCKS;
            let group = match cached {
                Some((idx, pos)) if idx == group_index => pos,
                _ => {
                    let pos = self.group(disk, group_index)?;
                    cached = Some((group_index, pos));
                    pos
                }
            };
            set_bit(&mut self.groups[group].current, block, value);
        }
        Ok(())
    }

    /// Allocate up to `count` contiguous data blocks, searching from the
    /// transaction's hint; the first block and how many were found.
    pub(crate) fn allocate_data(&mut self, disk: &Disk, count: u64) -> Result<(u64, u64)> {
        if count == 0 {
            return Err(EINVAL);
        }
        let groups = disk.blocks.div_ceil(ALLOCATION_GROUP_BLOCKS);
        let mut group_index = self.hint / ALLOCATION_GROUP_BLOCKS;
        for _ in 0..=groups {
            let group = self.group(disk, group_index)?;
            let group_base = group_index * ALLOCATION_GROUP_BLOCKS;
            let first = group_base.max(self.hint);
            let end = (group_base + ALLOCATION_GROUP_BLOCKS).min(disk.blocks);
            if first < end {
                let first_rel = first - group_base;
                let end_rel = end - group_base;
                let start_word = (first_rel / 64) as usize;
                let end_word = end_rel.div_ceil(64) as usize;
                let g = &mut self.groups[group];
                let mut found: Option<(u64, u64)> = None;
                for word_idx in start_word..end_word {
                    let off = word_idx * 8;
                    let w_base = (word_idx as u64) * 64;
                    let c_word = u64::from_le_bytes([
                        g.committed[off],
                        g.committed[off + 1],
                        g.committed[off + 2],
                        g.committed[off + 3],
                        g.committed[off + 4],
                        g.committed[off + 5],
                        g.committed[off + 6],
                        g.committed[off + 7],
                    ]);
                    let cur_word = u64::from_le_bytes([
                        g.current[off],
                        g.current[off + 1],
                        g.current[off + 2],
                        g.current[off + 3],
                        g.current[off + 4],
                        g.current[off + 5],
                        g.current[off + 6],
                        g.current[off + 7],
                    ]);
                    let mut free = !(c_word | cur_word);
                    if first_rel > w_base {
                        free &= u64::MAX << (first_rel - w_base);
                    }
                    if end_rel < w_base + 64 {
                        free &= (1u64 << (end_rel - w_base)) - 1;
                    }
                    if let Some((start_rel, mut run)) = found {
                        if free == 0 || (free & 1) == 0 {
                            found = Some((start_rel, run));
                            break;
                        }
                        let more = u64::from((!free).trailing_zeros()).min(count - run);
                        let mask = if more == 64 {
                            u64::MAX
                        } else {
                            (1u64 << more) - 1
                        };
                        let updated = cur_word | mask;
                        g.current[off..off + 8].copy_from_slice(&updated.to_le_bytes());
                        run += more;
                        found = Some((start_rel, run));
                        if run == count || more < 64 {
                            break;
                        }
                    } else if free != 0 {
                        let bit_pos = u64::from(free.trailing_zeros());
                        let shifted = free >> bit_pos;
                        let run = u64::from((!shifted).trailing_zeros()).min(count);
                        let mask = if run == 64 {
                            u64::MAX
                        } else {
                            ((1u64 << run) - 1) << bit_pos
                        };
                        let updated = cur_word | mask;
                        g.current[off..off + 8].copy_from_slice(&updated.to_le_bytes());
                        let start_rel = w_base + bit_pos;
                        found = Some((start_rel, run));
                        if run == count || bit_pos + run < 64 {
                            break;
                        }
                    }
                }
                if let Some((start_rel, run)) = found {
                    let block = group_base + start_rel;
                    self.data_allocated += run;
                    self.hint = block + run;
                    return Ok((block, run));
                }
            }
            group_index = next_group(group_index, groups);
            self.hint = group_index * ALLOCATION_GROUP_BLOCKS;
        }
        Err(ENOSPC)
    }

    /// Take up to `count` raw free blocks for the workspace, scanning at
    /// most `count` groups from `cursor`; the cursor to continue from.
    pub(crate) fn refill(
        &mut self,
        disk: &Disk,
        slots: &[u64],
        mut cursor: u64,
        count: usize,
        out: &mut KVec<u64>,
    ) -> Result<u64> {
        let groups = disk.blocks.div_ceil(ALLOCATION_GROUP_BLOCKS);
        for _ in 0..groups.min(count as u64) {
            let index = cursor;
            cursor = next_group(index, groups);
            let group = self.group(disk, index)?;
            let end = ((index + 1) * ALLOCATION_GROUP_BLOCKS).min(disk.blocks);
            for block in index * ALLOCATION_GROUP_BLOCKS..end {
                if self.groups[group].free(block) && slots.binary_search(&block).is_err() {
                    out.push(block, GFP_KERNEL)?;
                    if out.len() == count {
                        return Ok(cursor);
                    }
                }
            }
        }
        Ok(cursor)
    }

    /// Release data blocks this transaction's writes superseded. Blocks the
    /// committed state owns stay allocated until a later transaction
    /// reclaims them; blocks this transaction allocated, which no committed
    /// root refers to, are free again at once.
    pub(crate) fn retire(&mut self, disk: &Disk, first: u64, count: u64) -> Result {
        let mut cached: Option<(u64, usize)> = None;
        for block in first..first + count {
            let group_index = block / ALLOCATION_GROUP_BLOCKS;
            let group = match cached {
                Some((idx, pos)) if idx == group_index => pos,
                _ => {
                    let pos = self.group(disk, group_index)?;
                    cached = Some((group_index, pos));
                    pos
                }
            };
            if !bit(&self.groups[group].committed, block) {
                set_bit(&mut self.groups[group].current, block, false);
                self.data_allocated = self.data_allocated.saturating_sub(1);
                continue;
            }
            match self.retired.last_mut() {
                Some((start, length))
                    if *start + *length == block && *length < u64::from(u32::MAX) =>
                {
                    *length += 1
                }
                _ => self.retired.push((block, 1), GFP_KERNEL)?,
            }
        }
        Ok(())
    }

    /// Write the touched groups into the allocation tree and the retired
    /// ranges into the cleanup tree, as commit begins.
    pub(crate) fn flush_space(&mut self, disk: &Disk) -> Result {
        let mut retired = KVec::new();
        core::mem::swap(&mut retired, &mut self.retired);
        for (first, count) in retired.iter() {
            let mut key = [0u8; 17];
            key[0] = 1;
            key[1..9].copy_from_slice(&self.generation.to_be_bytes());
            key[9..].copy_from_slice(&first.to_be_bytes());
            let mut value = [0u8; 8];
            value[..4].copy_from_slice(&(*count as u32).to_le_bytes());
            self.put(disk, TreeKind::Cleanup, &key, &value)?;
        }
        let mut groups = KVec::new();
        core::mem::swap(&mut groups, &mut self.groups);
        for group in groups.iter() {
            if group.current[..] != group.committed[..] {
                self.put(
                    disk,
                    TreeKind::Allocation,
                    &group.index.to_be_bytes(),
                    &group.current[..],
                )?;
            }
        }
        Ok(())
    }

    /// Reclaim data from generations both roots hold, up to 64 records and
    /// `RECLAIM_BLOCKS`, which keeps pace with rewrites. Split oversized
    /// ranges so none can stall reclamation. Return whether the batch filled.
    pub(crate) fn reclaim(
        &mut self,
        disk: &Disk,
        committed_cleanup: crate::ondisk::format::TreeRef,
    ) -> Result<bool> {
        // Key, first block, block count, and blocks to reclaim now.
        let mut records: KVec<([u8; 17], u64, u64, u64)> = KVec::new();
        let mut blocks = 0;
        let tree = Tree {
            sb: disk.sb,
            uuid: disk.uuid,
            blocks: disk.blocks,
            kind: TreeKind::Cleanup,
            root: Link::Disk(committed_cleanup),
            generation: disk.generation,
            drafts: &[],
        };
        tree.scan(&[1], &mut |key, value| {
            if key.first() != Some(&1) || key.len() != 17 {
                return Ok(false);
            }
            if crate::tree::be_u64(key, 1) > disk.generation {
                return Ok(false);
            }
            if records.len() == 64 || blocks == RECLAIM_BLOCKS {
                return Ok(false);
            }
            let count = value
                .get(..4)
                .and_then(|bytes| bytes.try_into().ok())
                .map_or(0, |bytes| u64::from(u32::from_le_bytes(bytes)));
            let take = count.min(RECLAIM_BLOCKS - blocks);
            let mut copy = [0u8; 17];
            copy.copy_from_slice(key);
            records.push((copy, crate::tree::be_u64(key, 9), count, take), GFP_KERNEL)?;
            blocks += take;
            Ok(true)
        })?;
        for (key, first, count, take) in records.iter() {
            self.delete(disk, TreeKind::Cleanup, key)?;
            if take < count {
                let mut rest = *key;
                rest[9..].copy_from_slice(&(first + take).to_be_bytes());
                let mut value = [0u8; 8];
                value[..4].copy_from_slice(&((count - take) as u32).to_le_bytes());
                self.put(disk, TreeKind::Cleanup, &rest, &value)?;
            }
            let mut cached: Option<(u64, usize)> = None;
            for block in *first..*first + *take {
                let group_index = block / ALLOCATION_GROUP_BLOCKS;
                let group = match cached {
                    Some((idx, pos)) if idx == group_index => pos,
                    _ => {
                        let pos = self.group(disk, group_index)?;
                        cached = Some((group_index, pos));
                        pos
                    }
                };
                set_bit(&mut self.groups[group].current, block, false);
            }
            self.reclaimed += take;
        }
        // A filled batch may have split the last record, so it says nothing
        // of what follows: report more, at worst one empty pass.
        Ok(records.len() == 64 || blocks == RECLAIM_BLOCKS)
    }

    /// Free blocks once this transaction commits, counting its live drafts.
    pub(crate) fn free_blocks(&self, committed: u64) -> u64 {
        (committed + self.reclaimed + self.superseded.len() as u64)
            .saturating_sub(self.data_allocated + self.live_drafts() as u64)
    }
}
