// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Filename-profile-2 names (FORMAT.md section 7): stored spellings and the
//! comparison keys that catalog entries are found by.

use core::cell::UnsafeCell;

use kernel::prelude::*;
use kernel::sync::Mutex;

use crate::ondisk::name::{self, Scratch, MAX_FOLDED_BYTES, MAX_STORED_BYTES};
use crate::tree;

/// Scratch for non-ASCII names, about 9 KiB: too large for the kernel
/// stack, so the module shares one.
struct Fold(UnsafeCell<Option<KBox<Mutex<Scratch>>>>);

// SAFETY: Written only by `init` and `fini`, at module load and unload,
// when no mount can read it.
unsafe impl Sync for Fold {}

static FOLD: Fold = Fold(UnsafeCell::new(None));

pub(crate) fn init() {
    // SAFETY: Module load; nothing reads `FOLD` yet.
    unsafe { *FOLD.0.get() = KBox::new(Mutex::new(Scratch::new()), GFP_KERNEL).ok() };
}

pub(crate) fn fini() {
    // SAFETY: Module unload; no mount is left.
    unsafe { *FOLD.0.get() = None };
}

fn scratch() -> Result<&'static Mutex<Scratch>> {
    // SAFETY: Set by `init` before any mount, cleared after the last.
    unsafe { (*FOLD.0.get()).as_deref() }.ok_or(ENOMEM)
}

pub(crate) fn validate_disk(stored: &[u8], folded: &[u8]) -> Result {
    name::validate_disk_name(stored, folded, &mut scratch()?.lock()).map_err(crate::errno)
}

/// `name`'s stored spelling and comparison key appended to `stored` and
/// `folded`; `Err` when it is not a valid name to create.
pub(crate) fn parse(name: &[u8], stored: &mut KVec<u8>, folded: &mut KVec<u8>) -> Result {
    let text = core::str::from_utf8(name).map_err(|_| EINVAL)?;
    let mut copy = |parsed: name::ParsedName<'_>| -> Result {
        stored.extend_from_slice(parsed.stored, GFP_KERNEL)?;
        folded.extend_from_slice(parsed.folded, GFP_KERNEL)
    };
    if text.is_ascii() {
        let mut buffer = [0; MAX_STORED_BYTES];
        let buffer = buffer.get_mut(..text.len()).ok_or(ENAMETOOLONG)?;
        return copy(name::parse_ascii(text, buffer).map_err(crate::errno)?);
    }
    let mut scratch = scratch()?.lock();
    copy(name::parse_unicode(text, &mut scratch).map_err(crate::errno)?)
}

/// The catalog key of `name`'s entry in `dir`, or `None` when no entry can
/// have that name.
pub(crate) fn entry_key(dir: u64, name: &[u8]) -> Result<Option<KVec<u8>>> {
    let mut key = KVec::with_capacity(9 + MAX_FOLDED_BYTES, GFP_KERNEL)?;
    key.extend_from_slice(&tree::prefix(dir, tree::ENTRY), GFP_KERNEL)?;
    let mut stored = KVec::new();
    let mut folded = KVec::new();
    if parse(name, &mut stored, &mut folded).is_err() {
        return Ok(None);
    }
    key.extend_from_slice(&folded, GFP_KERNEL)?;
    Ok(Some(key))
}
