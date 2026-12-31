// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Mounting: root selection, the volume state the engine locks, and the
//! VFS-level operations glue.c forwards.

use core::ffi::{c_int, c_void};
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::bindings::super_block;
use kernel::prelude::*;
use kernel::sync::{Mutex, MutexGuard};

use crate::edit::Txn;
use crate::ondisk::format::{
    self, Root, TreeKind, TreeRef, BLOCK_BYTES, LEGACY_REVISION,
    RESERVED_TOTAL_BLOCKS,
};
use crate::tree::{Block, Tree};
use crate::{commit, corrupt, errno, glue, namei, status};

const ROOT_A: u64 = 256;
/// Metadata pages a writable mount reads ahead of its check: 16 MiB, the
/// Linux driver's and the FUSE adapter's budget.
const PREFETCH_PAGES: usize = 4_096;
const MIN_DEVICE_BYTES: u64 = 256 << 20;
const MAX_DEVICE_BYTES: u64 = 32 << 40;

/// Everything a mount reads or changes, under the volume's lock.
pub(crate) struct State {
    /// The committed root, durable in both root slots.
    pub(crate) root: Root,
    /// The open transaction of a writable mount.
    pub(crate) txn: Option<Txn>,
    /// The committed workspace list of a writable mount.
    pub(crate) slots: KVVec<u64>,
    /// Set after a failed publication or an edit that stopped part-way;
    /// FORMAT.md section 3 allows no further mutation until remount.
    pub(crate) faulted: bool,
    /// Where the next transaction's data allocations start looking.
    pub(crate) hint: u64,
    /// Retired data may be reclaimable by a later commit.
    pub(crate) reclaim_pending: bool,
    /// File data written back but not yet on disk (`write::Pending`).
    pub(crate) pending: crate::write::Pending,
    /// What data reads last looked up (`file::MapCache`).
    pub(crate) map: crate::file::MapCache,
}

impl State {
    pub(crate) fn tree_root(&self, kind: TreeKind) -> TreeRef {
        match kind {
            TreeKind::Catalog => self.root.catalog,
            TreeKind::Allocation => self.root.allocation,
            _ => self.root.cleanup,
        }
    }

    /// Changes whenever a record may have: identifies the state a record
    /// was read in.
    pub(crate) fn stamp(&self) -> (u64, u64) {
        (
            self.root.generation,
            self.txn.as_ref().map_or(0, |txn| txn.edits),
        )
    }

    /// Free blocks, counting the open transaction's changes.
    pub(crate) fn free_blocks(&self) -> u64 {
        self.txn.as_ref().map_or(self.root.free_blocks, |txn| {
            txn.free_blocks(self.root.free_blocks)
        })
    }
}

/// A mounted volume, which glue.c keeps in its `struct carryfs_mount`.
pub(crate) struct Volume {
    pub(crate) writable: bool,
    /// glue.c's mount, which counts the data reads in flight.
    sb: *mut super_block,
    state: Mutex<State>,
    /// Set with `State::faulted`, for checks that skip the lock.
    fault_seen: AtomicBool,
}

unsafe extern "C" {
    fn carryfs_reads_wait(sb: *mut super_block);
}

impl Volume {
    /// Lock the volume. Metadata changes, data writes, and the start of
    /// each data read happen under it.
    pub(crate) fn lock(&self) -> Locked<'_> {
        Locked {
            state: self.state.lock(),
            sb: self.sb,
        }
    }

    /// Whether the volume faulted, without the lock.
    pub(crate) fn faulted(&self) -> bool {
        self.fault_seen.load(Ordering::Acquire)
    }
}

/// The locked volume state.
pub(crate) struct Locked<'a> {
    state: MutexGuard<'a, State>,
    sb: *mut super_block,
}

impl Locked<'_> {
    /// Wait for data reads in flight before a commit, so that none reads a
    /// block the commit reclaims. Reads begin under the lock, so no new
    /// one starts meanwhile; data writes finish under it.
    pub(crate) fn quiesce(&mut self) {
        // SAFETY: `sb` is the mounted volume's.
        unsafe { carryfs_reads_wait(self.sb) };
    }

    pub(crate) fn end_quiesce(&mut self) {}
}

impl Deref for Locked<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}

/// Fault the volume: FORMAT.md section 3 allows no further mutation until
/// remount.
pub(crate) fn fault(sb: *mut super_block, state: &mut State) {
    state.faulted = true;
    of(sb).fault_seen.store(true, Ordering::Release);
}

/// The volume of a mounted file system.
pub(crate) fn of<'a>(sb: *mut super_block) -> &'a Volume {
    // SAFETY: `carryfs_rust_mount` sets the volume before the mount is
    // reachable, and `carryfs_rust_unmount` frees it after the last user.
    unsafe { &*(glue::carryfs_volume(sb) as *const Volume) }
}

/// What glue.c records about a new mount.
#[repr(C)]
pub(crate) struct MountInfo {
    pub(crate) uuid: [u8; 16],
}

/// The decoded root in `slot`, or `None` when its checksum or contents are
/// invalid. A read error fails the mount: that slot may hold the newer root.
fn read_root(sb: *mut super_block, slot: u64, blocks: u64) -> Result<Option<Root>> {
    let block = Block::read(sb, slot)?;
    format::supported_root(Root::decode(block.data(), slot, blocks)).map_err(errno)
}

/// Mount the volume on glue.c's open device of `bytes` bytes and
/// `sector`-byte sectors.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_mount(
    sb: *mut super_block,
    bytes: u64,
    sector: u32,
    writable: bool,
    info: *mut MountInfo,
) -> c_int {
    match mount(sb, bytes, sector, writable) {
        Ok(uuid) => {
            // SAFETY: glue.c passes its `MountInfo` to fill.
            unsafe { (*info).uuid = uuid };
            0
        }
        Err(error) => {
            let volume = glue_volume(sb);
            if !volume.is_null() {
                // SAFETY: `mount` made it with `KBox::into_raw` and nothing
                // else uses an unmounted volume.
                drop(unsafe { KBox::from_raw(volume) });
                // SAFETY: As above.
                unsafe { glue::carryfs_set_volume(sb, core::ptr::null_mut()) };
            }
            error.to_errno()
        }
    }
}

fn glue_volume(sb: *mut super_block) -> *mut Volume {
    // SAFETY: glue.c passes its mount.
    unsafe { glue::carryfs_volume(sb) as *mut Volume }
}

fn mount(sb: *mut super_block, bytes: u64, sector: u32, writable: bool) -> Result<[u8; 16]> {
    // Sectors after the last whole block stay unused.
    let bytes = bytes - bytes % BLOCK_BYTES as u64;
    if !(MIN_DEVICE_BYTES..=MAX_DEVICE_BYTES).contains(&bytes) || !matches!(sector, 512 | 4096) {
        pr_err!("unsupported geometry: {bytes} bytes, {sector}-byte sectors\n");
        return Err(EINVAL);
    }
    let blocks = bytes / BLOCK_BYTES as u64;
    let a = read_root(sb, ROOT_A, blocks)?;
    let b = read_root(sb, blocks - 257, blocks)?;
    let root = *format::select_root(a.as_ref(), b.as_ref()).map_err(|error| {
        if let crate::ondisk::error::Error::Corrupt(reason) = error {
            pr_err!("no usable root: {reason}\n");
        }
        errno(error)
    })?;
    if writable && root.revision == LEGACY_REVISION {
        pr_err!("CarryFS 0.1.0 formatted this volume; mount it read-only or upgrade it\n");
        return Err(EROFS);
    }
    let volume = KBox::new(
        Volume {
            writable,
            sb,
            state: Mutex::new(State {
                root,
                txn: None,
                slots: KVVec::new(),
                faulted: false,
                hint: 0,
                reclaim_pending: true,
                pending: Default::default(),
                map: Default::default(),
            }),
            fault_seen: AtomicBool::new(false),
        },
        GFP_KERNEL,
    )?;
    // SAFETY: The mount is not reachable yet; `carryfs_rust_unmount` frees
    // the volume.
    unsafe { glue::carryfs_set_volume(sb, KBox::into_raw(volume).cast::<c_void>()) };
    {
        let state = of(sb).lock();
        for kind in [TreeKind::Catalog, TreeKind::Allocation, TreeKind::Cleanup] {
            Tree::new(sb, &state, kind).check_root()?;
        }
    }
    if writable {
        let clean = commit::is_clean(sb, &root);
        // The check below walks every page: read them first, a level of
        // each tree at a time and all at once, rather than one wait each.
        // Only a cache warms or not, so a failure here is left to the check.
        if !clean {
            let state = of(sb).lock();
            for kind in [TreeKind::Catalog, TreeKind::Allocation, TreeKind::Cleanup] {
                let _ = Tree::new(sb, &state, kind).prefetch(PREFETCH_PAGES, false);
            }
        }
        // The workspace list, the whole-volume check, and mirroring of the
        // selected root, before any allocation; then objects a crash left
        // unlinked but not yet removed.
        commit::open(sb, &mut of(sb).lock(), [a, b], clean)?;
        let orphans = commit::orphans(sb, &of(sb).lock())?;
        for object in orphans.iter() {
            namei::remove_object(sb, *object)?;
        }
    }
    let record = namei::read_record(sb, &of(sb).lock(), namei::ROOT)?;
    if record.first() != Some(&namei::DIRECTORY) {
        return Err(corrupt(
            root.catalog.block,
            crate::ondisk::error::Error::Corrupt("root is not a directory"),
        ));
    }
    Ok(root.uuid)
}

/// Publish what remains and free the volume; glue.c's unmount calls it
/// after flushing every vnode.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_unmount(sb: *mut super_block) -> c_int {
    let result = sync(sb);
    if result.is_ok() && of(sb).writable {
        let root = of(sb).lock().root;
        // A failure was logged and only costs the next mount its full check.
        let _ = commit::mark_clean(sb, &root);
    }
    let volume = glue_volume(sb);
    // SAFETY: `mount` made it with `KBox::into_raw`; every vnode is gone.
    drop(unsafe { KBox::from_raw(volume) });
    // SAFETY: glue.c passes its mount.
    unsafe { glue::carryfs_set_volume(sb, core::ptr::null_mut()) };
    status(result)
}

/// Write the pending file data and publish everything.
fn sync(sb: *mut super_block) -> Result {
    let volume = of(sb);
    if !volume.writable {
        return Ok(());
    }
    let mut state = volume.lock();
    let flushed = crate::write::flush(sb, &mut state);
    let committed = commit::commit(sb, &mut state);
    committed.and(flushed)
}

/// `VFS_SYNC`: publish the open transaction.
#[no_mangle]
unsafe extern "C" fn carryfs_rust_sync(sb: *mut super_block) -> c_int {
    status(sync(sb))
}

/// Space figures for `statvfs`, in 4 KiB blocks.
#[repr(C)]
pub(crate) struct Space {
    total: u64,
    free: u64,
    available: u64,
}

#[no_mangle]
unsafe extern "C" fn carryfs_rust_statvfs(sb: *mut super_block, space: *mut Space) {
    let state = of(sb).lock();
    let free = state.free_blocks();
    // SAFETY: glue.c passes its `Space` to fill.
    unsafe {
        *space = Space {
            total: state.root.blocks.saturating_sub(RESERVED_TOTAL_BLOCKS),
            free,
            available: free.saturating_sub(crate::namei::HEADROOM),
        };
    }
}
