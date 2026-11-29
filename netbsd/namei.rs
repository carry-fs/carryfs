// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0

//! Catalog records of objects and directory entries (FORMAT.md section 5).

use kernel::bindings::super_block;
use kernel::prelude::*;

use crate::tree::{self, le_u64, Tree};
use crate::volume::State;

/// The root directory's object ID.
pub(crate) const ROOT: u64 = 1;

/// Kinds of the catalog's inode records.
pub(crate) const FILE: u8 = 1;
pub(crate) const DIRECTORY: u8 = 2;
pub(crate) const SYMLINK: u8 = 3;

/// `object`'s inode record, as the open transaction sees it.
pub(crate) fn read_record(sb: *mut super_block, state: &State, object: u64) -> Result<KVec<u8>> {
    let key = tree::prefix(object, tree::INODE);
    let mut record = KVec::new();
    Tree::catalog(sb, state)
        .get(&key, |value| tree::append(&mut record, value))?
        .ok_or(ENOENT)?;
    Ok(record)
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
