//! Namespace and metadata operations: directories, inode attributes, rename,
//! remove, timestamps, and directory enumeration. File content is in `file`.

use super::Fault;
use crate::allocation::Transaction;
use crate::format::{
    ATTRIBUTE_HIDDEN, INODE_ATTRIBUTES, INODE_EXTRA_LINKS, INODE_MODE, MAX_EXTRA_LINKS, TreeKind,
    Validation, extra_links, validate_symlink_target,
};
use crate::name::{Name, validate_disk_name};
use crate::tree::{Forest, u64_le};
use crate::{BlockDevice, Error, MountMode, Result};

use super::{
    Access, AttributeChange, Attributes, Handle, Mode, NewAttributes, ObjectId, ObjectKind, ROOT,
    RemoveKind, Replace, Timestamp, Volume,
};

pub(super) const INODE_BYTES: usize = 128;

type RemovalGuard<'a> = Option<&'a mut dyn FnMut(&[u8]) -> Result<()>>;

pub(super) fn inode_key(object: u64) -> [u8; 9] {
    let mut key = [0; 9];
    key[..8].copy_from_slice(&object.to_be_bytes());
    key[8] = 1;
    key
}

/// Small stack-backed byte buffer for catalog keys and dirent values, avoiding
/// heap allocations for all normal filenames (up to 118 bytes).
const SMALL_BUF: usize = 128;

pub(super) enum SmallBytes {
    Inline { len: u8, bytes: [u8; SMALL_BUF] },
    Heap(Vec<u8>),
}

impl std::ops::Deref for SmallBytes {
    type Target = [u8];

    #[inline(always)]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Self::Heap(vec) => vec,
        }
    }
}

impl PartialEq for SmallBytes {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

pub(super) fn dirent_key(parent: u64, folded: &[u8]) -> SmallBytes {
    let total = 9 + folded.len();
    if total <= SMALL_BUF {
        let mut bytes = [0u8; SMALL_BUF];
        bytes[..8].copy_from_slice(&parent.to_be_bytes());
        bytes[8] = 2;
        bytes[9..total].copy_from_slice(folded);
        return SmallBytes::Inline {
            len: total as u8,
            bytes,
        };
    }
    let mut key = Vec::with_capacity(total);
    key.extend_from_slice(&parent.to_be_bytes());
    key.push(2);
    key.extend_from_slice(folded);
    SmallBytes::Heap(key)
}

fn dirent_key_after(parent: u64, folded: &[u8]) -> SmallBytes {
    let total = 10 + folded.len();
    if total <= SMALL_BUF {
        let mut bytes = [0u8; SMALL_BUF];
        bytes[..8].copy_from_slice(&parent.to_be_bytes());
        bytes[8] = 2;
        bytes[9..9 + folded.len()].copy_from_slice(folded);
        bytes[9 + folded.len()] = 0;
        return SmallBytes::Inline {
            len: total as u8,
            bytes,
        };
    }
    let mut key = Vec::with_capacity(total);
    key.extend_from_slice(&parent.to_be_bytes());
    key.push(2);
    key.extend_from_slice(folded);
    key.push(0);
    SmallBytes::Heap(key)
}

fn decode_timestamp(bytes: &[u8]) -> Result<Timestamp> {
    let seconds = i64::from_le_bytes(
        bytes[0..8]
            .try_into()
            .map_err(|_| Error::Corrupt("timestamp seconds"))?,
    );
    let nanos = u32::from_le_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| Error::Corrupt("timestamp nanos"))?,
    );
    Timestamp::new(seconds, nanos).map_err(|_| Error::Corrupt("timestamp out of range"))
}

fn encode_timestamp(bytes: &mut [u8], timestamp: Timestamp) {
    bytes[0..8].copy_from_slice(&timestamp.seconds().to_le_bytes());
    bytes[8..12].copy_from_slice(&timestamp.nanos().to_le_bytes());
    bytes[12..16].fill(0);
}

pub(super) struct Inode {
    pub(super) kind: ObjectKind,
    pub(super) orphan: bool,
    /// Flag bits 1 and 2: whether a symlink Windows made is a directory link.
    pub(super) directory_link: Option<bool>,
    /// A non-directory's parent is a hint: the directory of its newest entry.
    pub(super) parent: u64,
    pub(super) size: u64,
    pub(super) allocated_blocks: u64,
    pub(super) child_count: u64,
    /// A file's or symlink's directory entries beyond the first.
    pub(super) extra_links: u32,
    pub(super) creation: Timestamp,
    pub(super) modification: Timestamp,
    pub(super) metadata_change: Timestamp,
    /// The stored mode field: zero, or bit 15 and nine permission bits.
    pub(super) mode: u16,
    /// The stored attributes byte: bit 0 hidden.
    pub(super) attributes: u8,
    /// A symlink's target, stored after the fixed fields; empty otherwise.
    pub(super) target: Vec<u8>,
}

fn kind_code(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::File => 1,
        ObjectKind::Directory => 2,
        ObjectKind::Symlink => 3,
    }
}

fn kind_from_code(code: u8) -> Option<ObjectKind> {
    match code {
        1 => Some(ObjectKind::File),
        2 => Some(ObjectKind::Directory),
        3 => Some(ObjectKind::Symlink),
        _ => None,
    }
}

impl Inode {
    pub(super) fn decode(value: &[u8]) -> Result<Self> {
        if value.len() < INODE_BYTES {
            return Err(Error::Corrupt("invalid inode length"));
        }
        let kind = kind_from_code(value[0]).ok_or(Error::Corrupt("invalid inode type"))?;
        if (kind == ObjectKind::Symlink) != (value.len() > INODE_BYTES) {
            return Err(Error::Corrupt("invalid inode length"));
        }
        Ok(Self {
            kind,
            orphan: value[1] & 1 != 0,
            directory_link: (value[1] & 2 != 0).then_some(value[1] & 4 != 0),
            parent: u64_le(&value[8..16])?,
            size: u64_le(&value[16..24])?,
            allocated_blocks: u64_le(&value[24..32])?,
            child_count: u64_le(&value[32..40])?,
            extra_links: extra_links(value),
            creation: decode_timestamp(&value[40..56])?,
            modification: decode_timestamp(&value[56..72])?,
            metadata_change: decode_timestamp(&value[72..88])?,
            mode: u16::from_le_bytes([value[INODE_MODE], value[INODE_MODE + 1]]),
            attributes: value[INODE_ATTRIBUTES],
            target: value[INODE_BYTES..].to_vec(),
        })
    }

    pub(super) fn hidden(&self) -> bool {
        self.attributes & ATTRIBUTE_HIDDEN != 0
    }

    pub(super) fn encode(&self) -> SmallBytes {
        if self.target.is_empty() {
            let mut value = [0u8; SMALL_BUF];
            self.encode_fixed(&mut value);
            return SmallBytes::Inline {
                len: INODE_BYTES as u8,
                bytes: value,
            };
        }
        let mut value = vec![0; INODE_BYTES + self.target.len()];
        self.encode_fixed(&mut value[..INODE_BYTES]);
        value[INODE_BYTES..].copy_from_slice(&self.target);
        SmallBytes::Heap(value)
    }

    fn encode_fixed(&self, value: &mut [u8]) {
        value[0] = kind_code(self.kind);
        value[1] = u8::from(self.orphan)
            | match self.directory_link {
                None => 0,
                Some(false) => 2,
                Some(true) => 6,
            };
        value[INODE_MODE..INODE_MODE + 2].copy_from_slice(&self.mode.to_le_bytes());
        value[INODE_ATTRIBUTES] = self.attributes;
        value[8..16].copy_from_slice(&self.parent.to_le_bytes());
        value[16..24].copy_from_slice(&self.size.to_le_bytes());
        value[24..32].copy_from_slice(&self.allocated_blocks.to_le_bytes());
        value[32..40].copy_from_slice(&self.child_count.to_le_bytes());
        value[INODE_EXTRA_LINKS..INODE_EXTRA_LINKS + 4]
            .copy_from_slice(&self.extra_links.to_le_bytes());
        encode_timestamp(&mut value[40..56], self.creation);
        encode_timestamp(&mut value[56..72], self.modification);
        encode_timestamp(&mut value[72..88], self.metadata_change);
    }
}

pub(super) struct DirentValue<'a> {
    pub(super) target: u64,
    pub(super) kind: ObjectKind,
    pub(super) stored_name: &'a [u8],
}

impl<'a> DirentValue<'a> {
    pub(super) fn decode(value: &'a [u8]) -> Result<Self> {
        if value.len() < 12 {
            return Err(Error::Corrupt("invalid directory entry length"));
        }
        let target = u64_le(&value[0..8])?;
        let kind =
            kind_from_code(value[8]).ok_or(Error::Corrupt("invalid directory entry type"))?;
        let name_len = usize::from(u16::from_le_bytes(
            value[10..12]
                .try_into()
                .map_err(|_| Error::Corrupt("directory entry name length"))?,
        ));
        if value.len() != 12 + name_len {
            return Err(Error::Corrupt("directory entry length mismatch"));
        }
        Ok(Self {
            target,
            kind,
            stored_name: &value[12..],
        })
    }

    pub(super) fn encode(&self) -> Result<SmallBytes> {
        let name_len = u16::try_from(self.stored_name.len())
            .map_err(|_| Error::InvalidInput("name is too long"))?;
        let total = 12 + self.stored_name.len();
        if total <= SMALL_BUF {
            let mut value = [0u8; SMALL_BUF];
            value[0..8].copy_from_slice(&self.target.to_le_bytes());
            value[8] = kind_code(self.kind);
            value[10..12].copy_from_slice(&name_len.to_le_bytes());
            value[12..total].copy_from_slice(self.stored_name);
            return Ok(SmallBytes::Inline {
                len: total as u8,
                bytes: value,
            });
        }
        let mut value = vec![0; total];
        value[0..8].copy_from_slice(&self.target.to_le_bytes());
        value[8] = kind_code(self.kind);
        value[10..12].copy_from_slice(&name_len.to_le_bytes());
        value[12..].copy_from_slice(self.stored_name);
        Ok(SmallBytes::Heap(value))
    }
}

/// Up to 63 directory entries, with an optional continuation cursor.
#[derive(Clone, Debug)]
pub struct DirectoryPage {
    /// Entries in this page, in comparison-key order.
    pub entries: Vec<DirectoryEntry>,
    /// Present when more entries remain; pass to the next `read_directory` call.
    pub cursor: Option<DirectoryCursor>,
}

/// One directory entry: a child's name, object ID, and type.
#[derive(Clone, Debug)]
pub struct DirectoryEntry {
    /// The child's validated name.
    pub name: Name,
    /// The child's object ID.
    pub object: ObjectId,
    /// Whether the child is a file or a directory.
    pub kind: ObjectKind,
}

/// An opaque continuation cursor for `read_directory`.
///
/// Bound to the mount instance, the directory, and the namespace epoch at
/// issue time. Any namespace mutation anywhere in the volume invalidates
/// every open cursor, not only the affected directory's.
#[derive(Clone, Debug)]
pub struct DirectoryCursor {
    mount: u64,
    directory: ObjectId,
    epoch: u64,
    key: Vec<u8>,
}

fn dirent_prefix_match(object: u64, key: &[u8]) -> bool {
    key.len() >= 9 && key[..8] == object.to_be_bytes() && key[8] == 2
}

impl<D: BlockDevice> Volume<D> {
    /// Run one edit. An eager volume publishes it as its own plan. With
    /// deferred checkpoints it joins the open batch while the batch stays
    /// sealable (`Transaction::fits_batch`); otherwise the batch is sealed
    /// without it and it runs as its own plan. A failed or refused edit leaves
    /// the batch as it found it.
    pub(super) fn edit<T>(
        &mut self,
        mut edit: impl FnMut(&mut Transaction<'_, D>) -> Result<T>,
    ) -> Result<T> {
        self.edit_with_data(&[], |transaction, _| edit(transaction))
    }

    /// Run one edit that may borrow `data` directly into `transaction` for the
    /// duration of the transaction (zero-copy writes).
    pub(super) fn edit_with_data<T>(
        &mut self,
        data: &[u8],
        mut edit: impl for<'t> FnMut(&mut Transaction<'t, D>, &'t [u8]) -> Result<T>,
    ) -> Result<T> {
        self.writable()?;
        if self.chain.is_some() {
            if let Some(result) = self.edit_batched(data, &mut edit)? {
                return Ok(result);
            }
            self.seal_batch()?;
            // Between checkpoints no maintenance trims the workspace and
            // superseded pages stay in it, so a long stream of edits, such as
            // an unbatched `rm -rf`, can overflow its 12,500 slots. A
            // failed plan writes nothing: `sync` trims and checkpoints, then
            // the edit runs once more.
            match self.edit_alone(data, &mut edit) {
                Err(Error::LimitExceeded | Error::NoSpace) if self.has_unsynced_changes() => {
                    self.sync()?;
                }
                result => return result,
            }
        }
        self.edit_alone(data, &mut edit)
    }

    /// Apply `edit` to the open batch. `Ok(None)` means the batch refused it:
    /// it broke a batch bound, or hit a limit the batch may have caused, and
    /// has been undone.
    fn edit_batched<T>(
        &mut self,
        data: &[u8],
        edit: &mut impl for<'t> FnMut(&mut Transaction<'t, D>, &'t [u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        let pending = self.batch.take();
        let fresh = pending.is_none();
        let outcome = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            let chain = self
                .chain
                .as_ref()
                .ok_or(Error::InvalidInput("batch without deferred checkpoints"))?;
            let context = crate::allocation::Context {
                cache: &mut self.cache,
                durable: Some((&chain.durable, &chain.excluded)),
            };
            let mut transaction = match pending {
                Some(pending) => Transaction::resume(device, root, context, pending)?,
                None => Transaction::cached(device, root, Some(context))?,
            };
            let undo = transaction.mark();
            let kept = match edit(&mut transaction, data) {
                Ok(value) if transaction.fits_batch() => Some(Ok(value)),
                Ok(_) | Err(Error::LimitExceeded | Error::NoSpace) => None,
                Err(error) => Some(Err(error)),
            };
            if !matches!(kept, Some(Ok(_))) {
                transaction.rewind(undo);
            }
            // An accepted operation's data leaves now; a rewound one held none.
            let sent = transaction.forest.send_data();
            Ok((kept, sent, transaction.suspend()))
        })();
        let (kept, pending) = match outcome {
            // Some pages may have reached blocks the batch no longer
            // tracks, so fault, as a failed publication does.
            Ok((_, Err(error), _)) => {
                self.set_fault(Fault::Publication);
                return self.record_corruption(Err(error));
            }
            Ok((kept, Ok(()), pending)) => (kept, pending),
            // Resuming failed, so the batch is gone with acknowledged
            // operations in it: fault, as a failed publication does.
            Err(error) if !fresh => {
                self.set_fault(Fault::Publication);
                return self.record_corruption(Err(error));
            }
            Err(error) => return self.record_corruption(Err(error)),
        };
        let keep = matches!(kept, Some(Ok(_))) || !fresh;
        if keep {
            self.batch = Some(pending);
        }
        match kept {
            Some(Ok(value)) => Ok(Some(value)),
            Some(Err(error)) => self.record_corruption(Err(error)),
            None => Ok(None),
        }
    }

    /// Run one edit as its own mirrored transaction.
    fn edit_alone<T>(
        &mut self,
        data: &[u8],
        edit: &mut impl for<'t> FnMut(&mut Transaction<'t, D>, &'t [u8]) -> Result<T>,
    ) -> Result<T> {
        let prepared = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            let context = crate::allocation::Context {
                cache: &mut self.cache,
                durable: self
                    .chain
                    .as_ref()
                    .map(|chain| (&chain.durable, &chain.excluded)),
            };
            let mut transaction = Transaction::cached(device, root, Some(context))?;
            let result = edit(&mut transaction, data)?;
            let plan = transaction.seal(false)?;
            Ok((result, plan.into_parts(root)?))
        })();
        let (result, (next, writes, returned, slots, built, data_pages)) =
            self.record_corruption(prepared)?;
        self.publish(
            next,
            super::block_writes(writes),
            &returned,
            slots,
            built,
            data_pages,
        )?;
        Ok(result)
    }

    /// Seal the open batch as one plan and publish it. The batch holds
    /// operations only while `fits_batch` says its seal cannot fail, so this
    /// fails only on a device error or a bug. Either faults the volume, which
    /// loses the batch as a crash would.
    pub(super) fn seal_batch(&mut self) -> Result<()> {
        let Some(pending) = self.batch.take() else {
            return Ok(());
        };
        let prepared = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            let chain = self
                .chain
                .as_ref()
                .ok_or(Error::InvalidInput("batch without deferred checkpoints"))?;
            let context = crate::allocation::Context {
                cache: &mut self.cache,
                durable: Some((&chain.durable, &chain.excluded)),
            };
            Transaction::resume(device, root, context, pending)?
                .seal(false)?
                .into_parts(root)
        })();
        let (next, writes, returned, slots, built, data_pages) = match prepared {
            Ok(parts) => parts,
            Err(error) => {
                // Space and budget are what `fits_batch` bounds; failing on
                // either would mean a bound is wrong, so tests stop here.
                debug_assert!(
                    !matches!(error, Error::NoSpace | Error::LimitExceeded),
                    "a batch that fit failed to seal: {error:?}"
                );
                self.set_fault(Fault::Publication);
                return self.record_corruption(Err(error));
            }
        };
        self.publish(
            next,
            super::block_writes(writes),
            &returned,
            slots,
            built,
            data_pages,
        )
    }

    pub(super) fn read_catalog<T>(
        &mut self,
        read: impl FnOnce(&mut Forest<'_, D>, crate::tree::Edge) -> Result<T>,
    ) -> Result<T> {
        self.read_catalog_with_cache(true, read)
    }

    pub(super) fn read_catalog_fresh<T>(
        &mut self,
        read: impl FnOnce(&mut Forest<'_, D>, crate::tree::Edge) -> Result<T>,
    ) -> Result<T> {
        self.read_catalog_with_cache(false, read)
    }

    /// Run `read` with a catalog `Forest` and its root `TreeRef` (or open batch
    /// `Edge`), avoiding an upfront `forest.root()` read when uncached.
    pub(super) fn with_catalog_forest<T>(
        &mut self,
        reuse_readonly_cache: bool,
        read: impl FnOnce(
            &mut Forest<'_, D>,
            std::result::Result<crate::tree::Edge, crate::format::TreeRef>,
        ) -> Result<T>,
    ) -> Result<T> {
        self.readable()?;
        let result = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            if let Some(batch) = self.batch.as_mut() {
                return batch.read(device, root, &mut self.cache, |forest, catalog| {
                    read(forest, Ok(catalog))
                });
            }
            let cache = if device.mode() == MountMode::ReadWrite
                || self.inspection_metadata_cache
                || (reuse_readonly_cache && self.readonly_metadata_cache)
            {
                Some(&mut self.cache)
            } else {
                None
            };
            let mut forest = Forest::cached(device, root, cache)?;
            read(&mut forest, Err(root.catalog))
        })();
        self.record_corruption(result)
    }

    fn read_catalog_with_cache<T>(
        &mut self,
        reuse_readonly_cache: bool,
        read: impl FnOnce(&mut Forest<'_, D>, crate::tree::Edge) -> Result<T>,
    ) -> Result<T> {
        self.readable()?;
        let result = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            // An open batch holds edits no published root has yet.
            if let Some(batch) = self.batch.as_mut() {
                return batch.read(device, root, &mut self.cache, read);
            }
            // Inspection opts into fresh reads; mounted read-only calls may
            // retain the same bounded, checksummed nodes as writable calls.
            // Passing `None` on fresh reads lets `Forest` descend only the
            // target child instead of loading every sibling summary into a
            // short-lived local cache.
            let cache = if device.mode() == MountMode::ReadWrite
                || self.inspection_metadata_cache
                || (reuse_readonly_cache && self.readonly_metadata_cache)
            {
                Some(&mut self.cache)
            } else {
                None
            };
            let mut forest = Forest::cached(device, root, cache)?;
            let catalog = forest.root(root.catalog, TreeKind::Catalog)?;
            read(&mut forest, catalog)
        })();
        self.record_corruption(result)
    }

    fn lookup_catalog_with<T>(
        &mut self,
        reuse_readonly_cache: bool,
        key: &[u8],
        read: impl FnMut(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        self.readable()?;
        let result = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            if let Some(batch) = self.batch.as_mut() {
                return batch.read(device, root, &mut self.cache, |forest, catalog| {
                    forest.lookup_with(&catalog, TreeKind::Catalog, key, read)
                });
            }
            let cache = if device.mode() == MountMode::ReadWrite
                || self.inspection_metadata_cache
                || (reuse_readonly_cache && self.readonly_metadata_cache)
            {
                Some(&mut self.cache)
            } else {
                None
            };
            let mut forest = Forest::cached(device, root, cache)?;
            forest.lookup_root_with(root.catalog, TreeKind::Catalog, key, read)
        })();
        self.record_corruption(result)
    }

    /// Resolve a child's object ID by parent and name.
    pub fn lookup(&mut self, parent: ObjectId, name: &Name) -> Result<ObjectId> {
        let key = dirent_key(parent.0, &name.folded);
        self.lookup_catalog_with(true, &key, |value| {
            DirentValue::decode(value).map(|dirent| ObjectId(dirent.target))
        })?
        .ok_or(Error::NotFound)
    }

    /// Resolve a child and return its stored spelling and type with its ID.
    ///
    /// Lookup is case-insensitive, so the stored spelling can differ from the
    /// requested one. Adapters that report a normalized name, such as Windows
    /// `FileNameInformation`, return the stored spelling.
    pub fn lookup_entry(&mut self, parent: ObjectId, name: &Name) -> Result<DirectoryEntry> {
        let key = dirent_key(parent.0, &name.folded);
        self.lookup_catalog_with(true, &key, |value| -> Result<_> {
            let dirent = DirentValue::decode(value)?;
            validate_disk_name(dirent.stored_name, &key[9..])?;
            Ok(DirectoryEntry {
                name: Name {
                    stored: dirent.stored_name.to_vec(),
                    folded: name.folded.clone(),
                },
                object: ObjectId(dirent.target),
                kind: dirent.kind,
            })
        })?
        .ok_or(Error::NotFound)
    }

    /// Read an object's type, size, and stored timestamps.
    pub fn attributes(&mut self, object: ObjectId) -> Result<Attributes> {
        self.attributes_with_cache(object, true)
    }

    pub(super) fn attributes_fresh(&mut self, object: ObjectId) -> Result<Attributes> {
        self.attributes_with_cache(object, false)
    }

    fn decode_attributes(value: &[u8]) -> Result<Attributes> {
        let inode = Inode::decode(value)?;
        Ok(Attributes {
            kind: inode.kind,
            size: inode.size,
            allocated_bytes: inode
                .allocated_blocks
                .checked_mul(4096)
                .ok_or(Error::Corrupt("allocated bytes overflow"))?,
            parent: ObjectId(inode.parent),
            links: if inode.orphan {
                0
            } else {
                inode.extra_links + 1
            },
            creation: inode.creation,
            modification: inode.modification,
            metadata_change: inode.metadata_change,
            orphan: inode.orphan,
            directory_link: inode.directory_link,
            mode: Mode::decode(inode.kind, inode.mode),
            hidden: inode.hidden(),
        })
    }

    fn attributes_with_cache(&mut self, object: ObjectId, reuse: bool) -> Result<Attributes> {
        let key = inode_key(object.0);
        self.lookup_catalog_with(reuse, &key, Self::decode_attributes)?
            .ok_or(Error::NotFound)
    }

    /// Read attributes for a batch of objects in a single catalog session.
    ///
    /// Lookups are ordered by `ObjectId` so neighboring inodes reuse the
    /// B+tree finger cache on the same leaf page, and results are returned in
    /// the caller's original order (`None` for any missing object).
    pub fn attributes_batch(&mut self, objects: &[ObjectId]) -> Result<Vec<Option<Attributes>>> {
        self.readable()?;
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        let mut order: Vec<(u64, usize)> = objects
            .iter()
            .enumerate()
            .map(|(index, object)| (object.0, index))
            .collect();
        if order.len() > 4 {
            order.sort_unstable_by_key(|&(id, _)| id);
        }
        let result = (|| {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            let mut out = vec![None; objects.len()];
            if let Some(batch) = self.batch.as_mut() {
                batch.read(device, root, &mut self.cache, |forest, catalog| {
                    for &(id, slot) in &order {
                        let key = inode_key(id);
                        out[slot] = forest.lookup_with(
                            &catalog,
                            TreeKind::Catalog,
                            &key,
                            Self::decode_attributes,
                        )?;
                    }
                    Ok(())
                })?;
                return Ok(out);
            }
            let cache = if device.mode() == MountMode::ReadWrite
                || self.inspection_metadata_cache
                || self.readonly_metadata_cache
            {
                Some(&mut self.cache)
            } else {
                None
            };
            let mut forest = Forest::cached(device, root, cache)?;
            for &(id, slot) in &order {
                let key = inode_key(id);
                out[slot] = forest.lookup_root_with(
                    root.catalog,
                    TreeKind::Catalog,
                    &key,
                    Self::decode_attributes,
                )?;
            }
            Ok(out)
        })();
        self.record_corruption(result)
    }

    /// Read attributes for a handle's object.
    pub fn handle_attributes(&mut self, handle: &Handle) -> Result<Attributes> {
        let object = self.handles.validate(handle)?;
        self.attributes(object)
    }

    /// Return the object ID a live handle refers to.
    pub fn handle_object(&self, handle: &Handle) -> Result<ObjectId> {
        self.handles.validate(handle)
    }

    /// Create a new empty directory under `parent` with default attributes.
    pub fn create_directory(&mut self, parent: ObjectId, name: Name) -> Result<ObjectId> {
        self.create_directory_with(parent, name, NewAttributes::default())
    }

    /// Create a new empty directory under `parent`.
    pub fn create_directory_with(
        &mut self,
        parent: ObjectId,
        name: Name,
        new: NewAttributes,
    ) -> Result<ObjectId> {
        self.create(parent, name, ObjectKind::Directory, new)
    }

    /// Create a symlink to `target` under `parent`. The target is 1 through
    /// 1,023 bytes of UTF-8 without NUL, stored verbatim and never resolved.
    pub fn create_symlink(
        &mut self,
        parent: ObjectId,
        name: Name,
        target: &[u8],
    ) -> Result<ObjectId> {
        validate_symlink_target(target, Validation::Input)?;
        self.create_with(
            parent,
            name,
            ObjectKind::Symlink,
            target,
            NewAttributes::default(),
        )
    }

    /// Read a symlink's target.
    pub fn read_symlink(&mut self, object: ObjectId) -> Result<Vec<u8>> {
        self.read_symlink_with_cache(object, true)
    }

    pub(super) fn read_symlink_fresh(&mut self, object: ObjectId) -> Result<Vec<u8>> {
        self.read_symlink_with_cache(object, false)
    }

    fn read_symlink_with_cache(&mut self, object: ObjectId, reuse: bool) -> Result<Vec<u8>> {
        let key = inode_key(object.0);
        let inode = self
            .lookup_catalog_with(reuse, &key, Inode::decode)?
            .ok_or(Error::NotFound)?;
        if inode.kind != ObjectKind::Symlink {
            return Err(Error::WrongType);
        }
        Ok(inode.target)
    }

    /// Turn the empty regular file or empty directory `name` under `parent`
    /// into a symlink to `target`, keeping its ID and creation time. Windows
    /// creates a link this way: it creates an object, then sets its reparse point.
    pub fn make_symlink(&mut self, parent: ObjectId, name: &Name, target: &[u8]) -> Result<()> {
        validate_symlink_target(target, Validation::Input)?;
        let now = Timestamp::now()?;
        self.edit(|transaction| make_symlink_in(transaction, parent.0, name, target, now))?;
        self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
        Ok(())
    }

    /// Create an empty object of `kind` and link it under `parent`.
    pub(super) fn create(
        &mut self,
        parent: ObjectId,
        name: Name,
        kind: ObjectKind,
        new: NewAttributes,
    ) -> Result<ObjectId> {
        self.create_with(parent, name, kind, &[], new)
    }

    fn create_with(
        &mut self,
        parent: ObjectId,
        name: Name,
        kind: ObjectKind,
        target: &[u8],
        new: NewAttributes,
    ) -> Result<ObjectId> {
        let now = Timestamp::now()?;
        let object = self.edit(|transaction| {
            create_in(transaction, parent, name.clone(), kind, target, new, now)
        })?;
        self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
        Ok(object)
    }

    /// Create an unnamed file, pinned until its handle closes or it is linked.
    pub fn create_tmpfile(
        &mut self,
        parent: ObjectId,
        new: NewAttributes,
    ) -> Result<(ObjectId, Handle)> {
        if !self.handles.has_room() {
            return Err(Error::LimitExceeded);
        }
        let now = Timestamp::now()?;
        let object = self.edit(|transaction| {
            create_object_in(transaction, parent, None, ObjectKind::File, &[], new, now)
        })?;
        let handle = self.handles.open(object, Access::ReadWrite)?;
        Ok((object, handle))
    }

    /// Give file or symlink `object` another directory entry. An orphan, such
    /// as an unnamed temporary file, becomes linked again; a named object
    /// gains an extra link.
    pub fn link(&mut self, object: ObjectId, parent: ObjectId, name: Name) -> Result<()> {
        let now = Timestamp::now()?;
        self.edit(|transaction| link_entry(transaction, object.0, parent.0, &name, now))?;
        self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
        Ok(())
    }

    /// Remove a file or an empty directory from its parent.
    ///
    /// Sets the object's orphan flag and records a cleanup marker; the actual
    /// catalog-interval detach happens later, in bounded maintenance.
    pub fn remove(&mut self, parent: ObjectId, name: &Name, kind: RemoveKind) -> Result<()> {
        self.remove_checked(parent, name, kind, None)
    }

    /// Remove an entry after checking its validated stored UTF-8 spelling.
    ///
    /// `before` runs at most once, before any namespace change. An error leaves the
    /// entry unchanged. Adapters can invalidate a cached spelling here without
    /// resolving the same entry twice. The edit retains [`Self::remove`]'s
    /// type checks, orphan handling and publication behavior.
    pub fn remove_with(
        &mut self,
        parent: ObjectId,
        name: &Name,
        kind: RemoveKind,
        before: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut before = Some(before);
        let mut refused = None;
        let mut guard = |stored: &[u8]| {
            if let Some(before) = before.take()
                && let Err(error) = before(stored)
            {
                refused = Some(error);
                // A guard's space/budget error must not trigger an edit retry.
                return Err(Error::InvalidInput("removal guard refused"));
            }
            Ok(())
        };
        let result = self.remove_checked(parent, name, kind, Some(&mut guard));
        match refused {
            Some(error) => Err(error),
            None => result,
        }
    }

    fn remove_checked(
        &mut self,
        parent: ObjectId,
        name: &Name,
        kind: RemoveKind,
        mut before: RemovalGuard<'_>,
    ) -> Result<()> {
        let now = Timestamp::now()?;
        let pinned = self.handles.pinned();
        self.edit(|transaction| {
            remove_entry(transaction, parent.0, name, kind, now, &pinned, &mut before)
        })?;
        self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
        Ok(())
    }

    /// Rename or move an object, optionally replacing an existing destination.
    pub fn rename(
        &mut self,
        source_parent: ObjectId,
        source: &Name,
        destination_parent: ObjectId,
        destination: Name,
        replace: Replace,
    ) -> Result<()> {
        if source_parent == destination_parent && source.folded == destination.folded {
            self.writable()?;
            let stored = self.read_catalog(|forest, catalog| {
                let key = dirent_key(source_parent.0, &source.folded);
                let value = forest
                    .lookup(&catalog, TreeKind::Catalog, &key)?
                    .ok_or(Error::NotFound)?;
                let dirent = DirentValue::decode(&value)?;
                validate_disk_name(dirent.stored_name, &key[9..])?;
                Ok(dirent.stored_name.to_vec())
            })?;
            if stored == destination.stored {
                return Ok(());
            }
            let now = Timestamp::now()?;
            self.edit(|transaction| {
                rename_spelling(transaction, source_parent.0, &destination, now)
            })?;
            self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
            return Ok(());
        }
        let now = Timestamp::now()?;
        self.edit(|transaction| {
            rename_move(
                transaction,
                source_parent.0,
                source,
                destination_parent.0,
                &destination,
                replace,
                now,
            )
        })?;
        self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
        Ok(())
    }

    /// Atomically exchange the objects two existing entries name, as macOS
    /// `renamex_np(RENAME_SWAP)` does. Types may differ; names stay put.
    pub fn swap(
        &mut self,
        first_parent: ObjectId,
        first: &Name,
        second_parent: ObjectId,
        second: &Name,
    ) -> Result<()> {
        let now = Timestamp::now()?;
        self.edit(|transaction| {
            swap_entries(
                transaction,
                [(first_parent.0, first), (second_parent.0, second)],
                now,
            )
        })?;
        self.namespace_epoch = self.namespace_epoch.wrapping_add(1);
        Ok(())
    }

    /// Read one bounded page of a directory's entries.
    pub fn read_directory(
        &mut self,
        directory: &Handle,
        cursor: Option<&DirectoryCursor>,
    ) -> Result<DirectoryPage> {
        let object = self.handles.validate(directory)?;
        if let Some(cursor) = cursor
            && (cursor.mount != self.mount
                || cursor.directory != object
                || cursor.epoch != self.namespace_epoch)
        {
            return Err(Error::DirectoryChanged);
        }
        let start = match cursor {
            Some(cursor) => {
                let mut key = Vec::with_capacity(cursor.key.len() + 1);
                key.extend_from_slice(&cursor.key);
                key.push(0);
                SmallBytes::Heap(key)
            }
            None => dirent_key(object.0, &[]),
        };
        self.directory_page(object, &start, true)
    }

    pub(super) fn read_directory_fresh(
        &mut self,
        directory: &Handle,
        cursor: Option<&DirectoryCursor>,
    ) -> Result<DirectoryPage> {
        let object = self.handles.validate(directory)?;
        if let Some(cursor) = cursor
            && (cursor.mount != self.mount
                || cursor.directory != object
                || cursor.epoch != self.namespace_epoch)
        {
            return Err(Error::DirectoryChanged);
        }
        let start = match cursor {
            Some(cursor) => {
                let mut key = Vec::with_capacity(cursor.key.len() + 1);
                key.extend_from_slice(&cursor.key);
                key.push(0);
                SmallBytes::Heap(key)
            }
            None => dirent_key(object.0, &[]),
        };
        self.directory_page(object, &start, false)
    }

    /// Read one bounded page of entries whose comparison keys follow `after`.
    ///
    /// Unlike a cursor, this survives namespace changes, as POSIX readdir and
    /// name-marker enumeration require: entries unchanged since the previous
    /// page appear exactly once; entries added or removed meanwhile may or may not.
    /// `after` need not still exist.
    pub fn read_directory_after(
        &mut self,
        directory: &Handle,
        after: &Name,
    ) -> Result<DirectoryPage> {
        let object = self.handles.validate(directory)?;
        let start = dirent_key_after(object.0, &after.folded);
        self.directory_page(object, &start, true)
    }

    /// Scan dirents of `object` from the inclusive catalog key `start`.
    fn directory_page(
        &mut self,
        object: ObjectId,
        start: &[u8],
        reuse: bool,
    ) -> Result<DirectoryPage> {
        let mount = self.mount;
        let epoch = self.namespace_epoch;
        let read = |forest: &mut Forest<'_, D>, catalog| {
            let kind = forest
                .lookup_with(&catalog, TreeKind::Catalog, &inode_key(object.0), |value| {
                    Inode::decode(value).map(|inode| inode.kind)
                })?
                .ok_or(Error::Corrupt("handle target inode is missing"))?;
            if kind != ObjectKind::Directory {
                return Err(Error::WrongType);
            }
            // Entries end where the directory's next record kind begins.
            let mut end = [0u8; 9];
            end[..8].copy_from_slice(&object.0.to_be_bytes());
            end[8] = 3;
            let mut entries = Vec::with_capacity(63);
            let mut needs_cursor = false;
            let mut last_key = Vec::new();
            forest.scan_before_with(
                &catalog,
                TreeKind::Catalog,
                start,
                Some(&end),
                64,
                |key, value| {
                    if !dirent_prefix_match(object.0, key) {
                        return Ok(false);
                    }
                    // The 64th record is only lookahead so a full page needs no second walk.
                    if entries.len() == 63 {
                        needs_cursor = true;
                        return Ok(false);
                    }
                    let dirent = DirentValue::decode(value)?;
                    validate_disk_name(dirent.stored_name, &key[9..])?;
                    if entries.len() == 62 {
                        last_key.clear();
                        last_key.extend_from_slice(key);
                    }
                    entries.push(DirectoryEntry {
                        name: Name {
                            stored: dirent.stored_name.to_vec(),
                            folded: key[9..].to_vec(),
                        },
                        object: ObjectId(dirent.target),
                        kind: dirent.kind,
                    });
                    Ok(true)
                },
            )?;
            let cursor = needs_cursor.then_some(DirectoryCursor {
                mount,
                directory: object,
                epoch,
                key: last_key,
            });
            Ok(DirectoryPage { entries, cursor })
        };
        if reuse {
            self.read_catalog(read)
        } else {
            self.read_catalog_fresh(read)
        }
    }

    /// Change timestamps, mode and hidden state in one inode rewrite. Always
    /// bumps the metadata-change time. A mode for a symlink is dropped: a
    /// symlink stores none.
    pub fn set_attributes(&mut self, handle: &Handle, change: AttributeChange) -> Result<()> {
        let object = self.handles.validate(handle)?;
        let now = Timestamp::now()?;
        self.edit(|transaction| {
            let key = inode_key(object.0);
            let mut inode = transaction
                .forest
                .lookup_with(&transaction.catalog, TreeKind::Catalog, &key, Inode::decode)?
                .ok_or(Error::Corrupt("handle target inode is missing"))?;
            if let Some(creation) = change.creation {
                inode.creation = creation;
            }
            if let Some(modification) = change.modification {
                inode.modification = modification;
            }
            if let Some(mode) = change.mode
                && inode.kind != ObjectKind::Symlink
            {
                inode.mode = mode.encode();
            }
            if let Some(hidden) = change.hidden {
                inode.attributes = if hidden {
                    inode.attributes | ATTRIBUTE_HIDDEN
                } else {
                    inode.attributes & !ATTRIBUTE_HIDDEN
                };
            }
            inode.metadata_change = now;
            let catalog = transaction.forest.put(
                transaction.catalog.clone(),
                TreeKind::Catalog,
                &key,
                &inode.encode(),
            )?;
            transaction.catalog = catalog;
            Ok(())
        })
    }

    /// Open a handle to a directory, pinning it against maintenance reclamation.
    pub fn open_directory(&mut self, object: ObjectId) -> Result<Handle> {
        let key = inode_key(object.0);
        let kind = self.read_catalog(|forest, catalog| {
            forest
                .lookup_with(&catalog, TreeKind::Catalog, &key, |value| {
                    Inode::decode(value).map(|inode| inode.kind)
                })?
                .ok_or(Error::NotFound)
        })?;
        if kind != ObjectKind::Directory {
            return Err(Error::WrongType);
        }
        self.handles.open(object, Access::Read)
    }

    /// Open an object by ID, including an orphan that still exists. Only
    /// regular files open for writing.
    pub fn open_object(&mut self, object: ObjectId, access: Access) -> Result<Handle> {
        if access == Access::ReadWrite {
            self.writable()?;
        }
        if self.attributes(object)?.kind != ObjectKind::File && access == Access::ReadWrite {
            return Err(Error::WrongType);
        }
        self.handles.open(object, access)
    }

    /// Pin a catalog object by ID without asserting its type.
    pub fn retain_object(&mut self, object: ObjectId) -> Result<Handle> {
        self.retain_object_with_cache(object, true)
    }

    pub(super) fn retain_object_fresh(&mut self, object: ObjectId) -> Result<Handle> {
        self.retain_object_with_cache(object, false)
    }

    fn retain_object_with_cache(&mut self, object: ObjectId, reuse: bool) -> Result<Handle> {
        let key = inode_key(object.0);
        let read = |forest: &mut Forest<'_, D>, catalog| {
            forest
                .lookup(&catalog, TreeKind::Catalog, &key)?
                .ok_or(Error::NotFound)
        };
        if reuse {
            self.read_catalog(read)?;
        } else {
            self.read_catalog_fresh(read)?;
        }
        self.handles.open(object, Access::Read)
    }

    /// Release a handle. Never publishes; the object may still be pinned by
    /// other open handles.
    pub fn close_handle(&mut self, handle: Handle) -> Result<()> {
        self.handles.close(handle)
    }
}

fn link_entry<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    object: u64,
    parent: u64,
    name: &Name,
    now: Timestamp,
) -> Result<()> {
    let catalog = transaction.catalog.clone();
    let key = inode_key(object);
    let mut inode = transaction
        .forest
        .lookup_with(&catalog, TreeKind::Catalog, &key, Inode::decode)?
        .ok_or(Error::NotFound)?;
    if inode.kind == ObjectKind::Directory {
        return Err(Error::WrongType);
    }
    let parent_key = inode_key(parent);
    let mut directory = transaction
        .forest
        .lookup_with(&catalog, TreeKind::Catalog, &parent_key, Inode::decode)?
        .ok_or(Error::NotFound)?;
    if directory.kind != ObjectKind::Directory {
        return Err(Error::WrongType);
    }
    if directory.orphan {
        return Err(Error::NotFound);
    }
    let entry_key = dirent_key(parent, &name.folded);
    if transaction
        .forest
        .lookup(&catalog, TreeKind::Catalog, &entry_key)?
        .is_some()
    {
        return Err(Error::NameCollision);
    }
    let relinked = inode.orphan;
    if relinked {
        inode.orphan = false;
    } else if inode.extra_links == MAX_EXTRA_LINKS {
        return Err(Error::LimitExceeded);
    } else {
        inode.extra_links += 1;
    }
    directory.child_count = directory
        .child_count
        .checked_add(1)
        .ok_or(Error::LimitExceeded)?;
    directory.modification = now;
    directory.metadata_change = now;
    inode.parent = parent;
    inode.metadata_change = now;
    let entry = DirentValue {
        target: object,
        kind: inode.kind,
        stored_name: &name.stored,
    }
    .encode()?;
    let catalog = transaction
        .forest
        .put(catalog, TreeKind::Catalog, &key, &inode.encode())?;
    let catalog =
        transaction
            .forest
            .put(catalog, TreeKind::Catalog, &parent_key, &directory.encode())?;
    transaction.catalog = transaction
        .forest
        .put(catalog, TreeKind::Catalog, &entry_key, &entry)?;
    if relinked {
        transaction.unmark_orphan(object)?;
    }
    Ok(())
}

fn remove_entry<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    parent: u64,
    name: &Name,
    kind: RemoveKind,
    now: Timestamp,
    pinned: &std::collections::BTreeSet<u64>,
    before: &mut RemovalGuard<'_>,
) -> Result<()> {
    let dirent_key_bytes = dirent_key(parent, &name.folded);
    let target = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &dirent_key_bytes,
            |dirent_value| {
                let dirent = DirentValue::decode(dirent_value)?;
                if let Some(before) = before.as_mut() {
                    validate_disk_name(dirent.stored_name, &dirent_key_bytes[9..])?;
                    before(dirent.stored_name)?;
                }
                Ok(dirent.target)
            },
        )?
        .ok_or(Error::NotFound)?;
    if target == ROOT.0 {
        return Err(Error::Corrupt("root cannot be removed"));
    }
    let target_key = inode_key(target);
    let mut target_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &target_key,
            Inode::decode,
        )?
        .ok_or(Error::Corrupt("directory entry has no inode"))?;
    if (kind == RemoveKind::Directory) != (target_inode.kind == ObjectKind::Directory) {
        return Err(Error::WrongType);
    }
    if target_inode.kind == ObjectKind::Directory && target_inode.child_count != 0 {
        return Err(Error::DirectoryNotEmpty);
    }
    let parent_key = inode_key(parent);
    let mut parent_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &parent_key,
            Inode::decode,
        )?
        .ok_or(Error::Corrupt("parent inode is missing"))?;
    parent_inode.child_count = parent_inode
        .child_count
        .checked_sub(1)
        .ok_or(Error::Corrupt("directory child count underflow"))?;
    parent_inode.modification = now;
    parent_inode.metadata_change = now;
    target_inode.metadata_change = now;

    let mut catalog = transaction.catalog.clone();
    catalog = transaction
        .forest
        .remove(catalog, TreeKind::Catalog, &dirent_key_bytes)?;
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &parent_key,
        &parent_inode.encode(),
    )?;
    transaction.catalog = catalog;
    unlink_object(transaction, target, target_inode, Some(pinned))
}

/// Drop one of `target`'s entries, already removed from its directory. A file
/// with extra links loses one; otherwise it becomes an orphan, or, when
/// `pinned` shows nothing holds it open, a small one goes now.
fn unlink_object<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    target: u64,
    mut inode: Inode,
    pinned: Option<&std::collections::BTreeSet<u64>>,
) -> Result<()> {
    if inode.extra_links > 0 {
        inode.extra_links -= 1;
    } else {
        // Nothing holds an unpinned small object open, so it goes now, in this
        // transaction, instead of as an orphan that maintenance removes later.
        if pinned.is_some_and(|pinned| !pinned.contains(&target))
            && transaction.remove_small_object(target)?
        {
            return Ok(());
        }
        inode.orphan = true;
        transaction.mark_orphan(target)?;
    }
    let catalog = transaction.catalog.clone();
    transaction.catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &inode_key(target),
        &inode.encode(),
    )?;
    Ok(())
}

fn rename_spelling<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    parent: u64,
    destination: &Name,
    now: Timestamp,
) -> Result<()> {
    let key = dirent_key(parent, &destination.folded);
    let (target, kind) = transaction
        .forest
        .lookup_with(&transaction.catalog, TreeKind::Catalog, &key, |value| {
            let dirent = DirentValue::decode(value)?;
            Ok((dirent.target, dirent.kind))
        })?
        .ok_or(Error::NotFound)?;
    let dirent = DirentValue {
        target,
        kind,
        stored_name: &destination.stored,
    };
    let target_key = inode_key(dirent.target);
    let mut target_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &target_key,
            Inode::decode,
        )?
        .ok_or(Error::Corrupt("directory entry has no inode"))?;
    target_inode.metadata_change = now;

    let parent_key = inode_key(parent);
    let mut parent_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &parent_key,
            Inode::decode,
        )?
        .ok_or(Error::Corrupt("parent inode is missing"))?;
    parent_inode.modification = now;
    parent_inode.metadata_change = now;

    let mut catalog = transaction.catalog.clone();
    catalog = transaction
        .forest
        .put(catalog, TreeKind::Catalog, &key, &dirent.encode()?)?;
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &target_key,
        &target_inode.encode(),
    )?;
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &parent_key,
        &parent_inode.encode(),
    )?;
    transaction.catalog = catalog;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn rename_move<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    source_parent: u64,
    source: &Name,
    destination_parent: u64,
    destination: &Name,
    replace: Replace,
    now: Timestamp,
) -> Result<()> {
    let source_key = dirent_key(source_parent, &source.folded);
    let (moved, moved_kind) = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &source_key,
            |value| {
                let dirent = DirentValue::decode(value)?;
                Ok((dirent.target, dirent.kind))
            },
        )?
        .ok_or(Error::NotFound)?;

    let destination_parent_key = inode_key(destination_parent);
    let mut destination_parent_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &destination_parent_key,
            Inode::decode,
        )?
        .ok_or(Error::NotFound)?;
    if destination_parent_inode.kind != ObjectKind::Directory {
        return Err(Error::WrongType);
    }
    if destination_parent_inode.orphan {
        return Err(Error::InvalidInput(
            "cannot create a child in an orphaned directory",
        ));
    }

    if moved_kind == ObjectKind::Directory {
        refuse_cycle(transaction, moved, destination_parent)?;
    }

    let destination_key = dirent_key(destination_parent, &destination.folded);
    let existing_destination = transaction.forest.lookup_with(
        &transaction.catalog,
        TreeKind::Catalog,
        &destination_key,
        |existing| {
            let dirent = DirentValue::decode(existing)?;
            Ok((dirent.target, dirent.kind))
        },
    )?;

    let mut replaced_target = None;
    if let Some((existing_target, existing_kind)) = existing_destination {
        if replace == Replace::Forbidden {
            return Err(Error::NameCollision);
        }
        // Both names are links to one file: POSIX rename changes nothing.
        if existing_target == moved {
            return Ok(());
        }
        // Any non-directory replaces any non-directory, as POSIX rename allows.
        if (existing_kind == ObjectKind::Directory) != (moved_kind == ObjectKind::Directory) {
            return Err(Error::WrongType);
        }
        if existing_kind == ObjectKind::Directory {
            let child_count = transaction
                .forest
                .lookup_with(
                    &transaction.catalog,
                    TreeKind::Catalog,
                    &inode_key(existing_target),
                    |value| Inode::decode(value).map(|inode| inode.child_count),
                )?
                .ok_or(Error::Corrupt("directory entry has no inode"))?;
            if child_count != 0 {
                return Err(Error::DirectoryNotEmpty);
            }
        }
        replaced_target = Some(existing_target);
    }

    let source_parent_key = inode_key(source_parent);
    let mut source_parent_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &source_parent_key,
            Inode::decode,
        )?
        .ok_or(Error::Corrupt("parent inode is missing"))?;

    let mut moved_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &inode_key(moved),
            Inode::decode,
        )?
        .ok_or(Error::Corrupt("directory entry has no inode"))?;
    moved_inode.parent = destination_parent;
    moved_inode.metadata_change = now;

    let destination_parent_update = if source_parent == destination_parent {
        None
    } else {
        if existing_destination.is_none() {
            destination_parent_inode.child_count = destination_parent_inode
                .child_count
                .checked_add(1)
                .ok_or(Error::LimitExceeded)?;
        }
        destination_parent_inode.modification = now;
        destination_parent_inode.metadata_change = now;
        Some(destination_parent_inode)
    };

    source_parent_inode.child_count = source_parent_inode
        .child_count
        .checked_sub(1)
        .ok_or(Error::Corrupt("directory child count underflow"))?;
    if destination_parent_update.is_none() && existing_destination.is_none() {
        source_parent_inode.child_count = source_parent_inode
            .child_count
            .checked_add(1)
            .ok_or(Error::LimitExceeded)?;
    }
    source_parent_inode.modification = now;
    source_parent_inode.metadata_change = now;

    let mut catalog = transaction.catalog.clone();
    catalog = transaction
        .forest
        .remove(catalog, TreeKind::Catalog, &source_key)?;
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &inode_key(moved),
        &moved_inode.encode(),
    )?;
    let destination_dirent = DirentValue {
        target: moved,
        kind: moved_kind,
        stored_name: &destination.stored,
    }
    .encode()?;
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &destination_key,
        &destination_dirent,
    )?;
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &source_parent_key,
        &source_parent_inode.encode(),
    )?;
    if let Some(inode) = &destination_parent_update {
        catalog = transaction.forest.put(
            catalog,
            TreeKind::Catalog,
            &destination_parent_key,
            &inode.encode(),
        )?;
    }
    transaction.catalog = catalog;
    if let Some(target) = replaced_target {
        let mut target_inode = transaction
            .forest
            .lookup_with(
                &transaction.catalog,
                TreeKind::Catalog,
                &inode_key(target),
                Inode::decode,
            )?
            .ok_or(Error::Corrupt("directory entry has no inode"))?;
        target_inode.metadata_change = now;
        // A replaced destination becomes an orphan even when unpinned.
        unlink_object(transaction, target, target_inode, None)?;
    }
    Ok(())
}

/// Refuse to put directory `moved` under `destination_parent` when that is
/// `moved` itself or one of its descendants.
fn refuse_cycle<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    moved: u64,
    destination_parent: u64,
) -> Result<()> {
    // A live directory has live ancestors, so a missing one is corruption. The
    // catalog is unedited here, so every step reads a disk page and the
    // forest's read budget bounds the walk.
    let mut current = destination_parent;
    while current != ROOT.0 {
        if current == moved {
            return Err(Error::InvalidInput(
                "cannot move a directory into itself or a descendant",
            ));
        }
        current = transaction
            .forest
            .lookup_with(
                &transaction.catalog,
                TreeKind::Catalog,
                &inode_key(current),
                |value| Inode::decode(value).map(|inode| inode.parent),
            )?
            .ok_or(Error::Corrupt("directory ancestor is missing"))?;
    }
    Ok(())
}

/// Exchange the objects of two existing entries. Each entry keeps its name.
fn swap_entries<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    entries: [(u64, &Name); 2],
    now: Timestamp,
) -> Result<()> {
    let keys = entries.map(|(parent, name)| dirent_key(parent, &name.folded));
    let mut found = Vec::with_capacity(2);
    for key in &keys {
        let value = transaction
            .forest
            .lookup(&transaction.catalog, TreeKind::Catalog, key)?
            .ok_or(Error::NotFound)?;
        let dirent = DirentValue::decode(&value)?;
        found.push((dirent.target, dirent.kind, dirent.stored_name.to_vec()));
    }
    if keys[0] == keys[1] || found[0].0 == found[1].0 {
        return Ok(());
    }
    let parents = entries.map(|(parent, _)| parent);
    for (side, _) in keys.iter().enumerate() {
        let (target, kind, _) = &found[1 - side];
        let (moved, parent) = (*target, parents[side]);
        if parents[0] != parents[1] && *kind == ObjectKind::Directory {
            refuse_cycle(transaction, moved, parent)?;
        }
    }
    let mut catalog = transaction.catalog.clone();
    for (side, key) in keys.iter().enumerate() {
        let (target, kind, _) = &found[1 - side];
        let (moved, parent) = (*target, parents[side]);
        let dirent = DirentValue {
            target: moved,
            kind: *kind,
            stored_name: &found[side].2,
        }
        .encode()?;
        catalog = transaction
            .forest
            .put(catalog, TreeKind::Catalog, key, &dirent)?;
        let mut inode = transaction
            .forest
            .lookup_with(
                &catalog,
                TreeKind::Catalog,
                &inode_key(moved),
                Inode::decode,
            )?
            .ok_or(Error::Corrupt("directory entry has no inode"))?;
        inode.parent = parent;
        inode.metadata_change = now;
        catalog = transaction.forest.put(
            catalog,
            TreeKind::Catalog,
            &inode_key(moved),
            &inode.encode(),
        )?;
    }
    let distinct = if parents[0] == parents[1] { 1 } else { 2 };
    for &parent in &parents[..distinct] {
        let mut inode = transaction
            .forest
            .lookup_with(
                &catalog,
                TreeKind::Catalog,
                &inode_key(parent),
                Inode::decode,
            )?
            .ok_or(Error::Corrupt("parent inode is missing"))?;
        inode.modification = now;
        inode.metadata_change = now;
        catalog = transaction.forest.put(
            catalog,
            TreeKind::Catalog,
            &inode_key(parent),
            &inode.encode(),
        )?;
    }
    transaction.catalog = catalog;
    Ok(())
}

/// Create an empty object of `kind` under `parent` inside `transaction`. The
/// edit validates everything before it changes the catalog and assigns the
/// transaction's catalog root last, so a failure leaves the transaction as it
/// found it apart from unreachable drafts.
pub(super) fn create_in<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    parent: ObjectId,
    name: Name,
    kind: ObjectKind,
    target: &[u8],
    new: NewAttributes,
    now: Timestamp,
) -> Result<ObjectId> {
    create_object_in(transaction, parent, Some(name), kind, target, new, now)
}

fn create_object_in<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    parent: ObjectId,
    name: Option<Name>,
    kind: ObjectKind,
    target: &[u8],
    new: NewAttributes,
    now: Timestamp,
) -> Result<ObjectId> {
    let parent_key = inode_key(parent.0);
    let mut parent_inode = transaction
        .forest
        .lookup_with(
            &transaction.catalog,
            TreeKind::Catalog,
            &parent_key,
            Inode::decode,
        )?
        .ok_or(Error::NotFound)?;
    if parent_inode.kind != ObjectKind::Directory {
        return Err(Error::WrongType);
    }
    if parent_inode.orphan {
        return Err(Error::InvalidInput(
            "cannot create a child in an orphaned directory",
        ));
    }
    let dirent_key_bytes = name.as_ref().map(|name| dirent_key(parent.0, &name.folded));
    if let Some(key) = &dirent_key_bytes
        && transaction
            .forest
            .lookup_with(&transaction.catalog, TreeKind::Catalog, key, |_| Ok(()))?
            .is_some()
    {
        return Err(Error::NameCollision);
    }
    let child = transaction.new_object()?;
    let child_inode = Inode {
        kind,
        orphan: name.is_none(),
        directory_link: None,
        parent: parent.0,
        size: target.len() as u64,
        allocated_blocks: 0,
        child_count: 0,
        extra_links: 0,
        creation: now,
        modification: now,
        metadata_change: now,
        mode: new.mode.map_or(0, Mode::encode),
        attributes: if new.hidden { ATTRIBUTE_HIDDEN } else { 0 },
        target: target.to_vec(),
    };
    let mut catalog = transaction.catalog.clone();
    catalog = transaction.forest.put(
        catalog,
        TreeKind::Catalog,
        &inode_key(child),
        &child_inode.encode(),
    )?;
    if let (Some(name), Some(key)) = (name, dirent_key_bytes) {
        let dirent = DirentValue {
            target: child,
            kind,
            stored_name: &name.stored,
        }
        .encode()?;
        parent_inode.child_count = parent_inode
            .child_count
            .checked_add(1)
            .ok_or(Error::LimitExceeded)?;
        parent_inode.modification = now;
        parent_inode.metadata_change = now;
        catalog = transaction
            .forest
            .put(catalog, TreeKind::Catalog, &key, &dirent)?;
        catalog = transaction.forest.put(
            catalog,
            TreeKind::Catalog,
            &parent_key,
            &parent_inode.encode(),
        )?;
    } else {
        transaction.mark_orphan(child)?;
    }
    transaction.catalog = catalog;
    Ok(ObjectId(child))
}

fn make_symlink_in<D: BlockDevice>(
    transaction: &mut Transaction<'_, D>,
    parent: u64,
    name: &Name,
    target: &[u8],
    now: Timestamp,
) -> Result<()> {
    let entry_key = dirent_key(parent, &name.folded);
    let entry_value = transaction
        .forest
        .lookup(&transaction.catalog, TreeKind::Catalog, &entry_key)?
        .ok_or(Error::NotFound)?;
    let mut entry = DirentValue::decode(&entry_value)?;
    let key = inode_key(entry.target);
    let mut inode = transaction
        .forest
        .lookup_with(&transaction.catalog, TreeKind::Catalog, &key, Inode::decode)?
        .ok_or(Error::NotFound)?;
    // An empty file has no extents or checksums, so only the inode changes.
    let empty = match inode.kind {
        // A symlink has exactly one entry, so a linked file cannot become one.
        ObjectKind::File => {
            inode.size == 0 && inode.allocated_blocks == 0 && inode.extra_links == 0
        }
        ObjectKind::Directory => inode.child_count == 0,
        ObjectKind::Symlink => false,
    };
    if !empty {
        return Err(Error::WrongType);
    }
    entry.kind = ObjectKind::Symlink;
    // Windows keeps directory and file links apart and asks for the one it created.
    inode.directory_link = Some(inode.kind == ObjectKind::Directory);
    inode.kind = ObjectKind::Symlink;
    // A symlink has no mode; hidden stays.
    inode.mode = 0;
    inode.size = target.len() as u64;
    inode.target = target.to_vec();
    inode.modification = now;
    inode.metadata_change = now;

    let mut catalog = transaction.catalog.clone();
    catalog = transaction
        .forest
        .put(catalog, TreeKind::Catalog, &key, &inode.encode())?;
    catalog = transaction
        .forest
        .put(catalog, TreeKind::Catalog, &entry_key, &entry.encode()?)?;
    transaction.catalog = catalog;
    Ok(())
}
