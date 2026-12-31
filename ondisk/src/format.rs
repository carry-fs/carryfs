//! Root and B+tree page encodings and their record schemas (FORMAT.md
//! sections 1 through 6).

use core::str;

use super::crc::{UNIT_BYTES, crc32c, crc32c_with_zero};
use super::error::{Error, Result};

/// Allocation unit and metadata page size.
pub const BLOCK_BYTES: usize = 4096;

/// Format revision this implementation writes (FORMAT.md). Inodes may record
/// a mode and attributes, extents may be unwritten, and files may have more
/// than one name.
pub const REVISION: u16 = 2;
/// Revision CarryFS 0.1.0 wrote, without those three. Its roots open read-only
/// until upgraded, and its pages stay valid under a revision 2 root. Any other
/// revision is rejected as unsupported.
pub const LEGACY_REVISION: u16 = 1;
/// Magic bytes at the start of each root.
pub const ROOT_MAGIC: &[u8; 8] = b"CFSXROOT";
const PAGE_MAGIC: &[u8; 8] = b"CFSXPAGE";
const ALLOCATION_BYTES: u32 = 4096;
/// Blocks in each reserved band at the ends of the volume.
pub const RESERVED_BLOCKS: u64 = 512;
/// Blocks in both reserved bands.
pub const RESERVED_TOTAL_BLOCKS: u64 = RESERVED_BLOCKS * 2;
/// The reserved block, after root A, that records a clean unmount.
pub const CLEAN_BLOCK: u64 = 257;
const CLEAN_MAGIC: &[u8; 8] = b"CFSXCLEN";
/// Exhaustion sentinel for object and job IDs.
pub const MAX_ID: u64 = i64::MAX as u64;
const MAX_FILE_BYTES: u64 = i64::MAX as u64;
/// One past the last logical block of the largest file.
pub const MAX_LOGICAL_BLOCK: u64 = (MAX_FILE_BYTES / 4096) + 1;
const MAX_CHECKSUM_GROUP: u64 = MAX_FILE_BYTES / (256 * UNIT_BYTES as u64);
/// Blocks per allocation group.
pub const ALLOCATION_GROUP_BLOCKS: u64 = 16_384;
const ALLOCATION_GROUP_BYTES: usize = 2_048;
/// Longest packed checksum group value.
pub const CHECKSUM_GROUP_BYTES: usize = 1_056;
const PAGE_PAYLOAD_OFFSET: usize = 80;
const PAGE_PAYLOAD_BYTES: usize = BLOCK_BYTES - PAGE_PAYLOAD_OFFSET;
const MAX_RECORD_BYTES: usize = 3_072;
/// Headroom for cleanup, space-reducing mutations, and bounded replacing writes.
pub const MAINTENANCE_RESERVE: u64 = 16_384;
/// Longest symlink target, macOS `MAXPATHLEN` less its NUL, so a link made on
/// any adapter reads on all of them.
pub const MAX_SYMLINK_TARGET: usize = 1_023;

/// This extent owns blocks whose device contents are not file data.
pub const EXTENT_UNWRITTEN: u32 = 1;

/// Inode offset of extra links: a file's or symlink's entries beyond the first.
pub const INODE_EXTRA_LINKS: usize = 88;
/// Most extra links an object may have, for 65,535 entries in all.
pub const MAX_EXTRA_LINKS: u32 = 65_534;

/// A record's extra links, which `validate_inode` has bounded.
pub fn extra_links(inode: &[u8]) -> u32 {
    u32::from_le_bytes([
        inode[INODE_EXTRA_LINKS],
        inode[INODE_EXTRA_LINKS + 1],
        inode[INODE_EXTRA_LINKS + 2],
        inode[INODE_EXTRA_LINKS + 3],
    ])
}

/// Weight of `object` in a checker's wrapping link sums: a bijective mix,
/// doubled and made odd. Distinct objects weigh differently, and no miscount
/// of one object below 2^127 sums to zero.
pub fn link_hash(object: u64) -> u128 {
    let mut x = object;
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (u128::from(x ^ (x >> 31)) << 1) | 1
}

/// Inode offset of the mode: zero, or `MODE_RECORDED` with the nine
/// permission bits.
pub const INODE_MODE: usize = 2;
/// Inode offset of the attributes byte.
pub const INODE_ATTRIBUTES: usize = 4;
/// Mode bit 15: a mode is recorded. Without it the type's default applies.
pub const MODE_RECORDED: u16 = 0x8000;
/// Attributes bit 0: the object is hidden.
pub const ATTRIBUTE_HIDDEN: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// A child or tree-root reference: the page's block and birth generation.
pub struct TreeRef {
    /// Block holding the page.
    pub block: u64,
    /// Generation the page was written in.
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// A current-root record (FORMAT.md section 3).
pub struct Root {
    /// Volume label; `None` when unnamed.
    pub label: Option<Label>,
    /// Volume identity, changed on every format.
    pub uuid: [u8; 16],
    /// `REVISION`, or `LEGACY_REVISION` for a volume not yet upgraded.
    pub revision: u16,
    /// Publication generation.
    pub generation: u64,
    /// Device length in blocks.
    pub blocks: u64,
    /// Catalog tree root.
    pub catalog: TreeRef,
    /// Allocation bitmap tree root.
    pub allocation: TreeRef,
    /// Cleanup tree root.
    pub cleanup: TreeRef,
    /// Next object ID to issue.
    pub next_object: u64,
    /// Free blocks, including the maintenance reserve.
    pub free_blocks: u64,
    /// Next cleanup-job ID to issue.
    pub next_job: u64,
    /// Selected workspace bank root.
    pub workspace: TreeRef,
    /// Next allocation group to scan for workspace refill.
    pub workspace_cursor: u64,
}

/// A volume label: 1 through 255 UTF-8 bytes, preserved verbatim, without
/// `/` or control characters, and not `.` or `..`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Label {
    len: u8,
    bytes: [u8; 255],
}

impl Label {
    /// Validate `label` as FORMAT.md section 1 requires.
    pub fn new(label: &[u8]) -> Result<Self> {
        let text =
            str::from_utf8(label).map_err(|_| Error::InvalidInput("invalid volume label"))?;
        if label.is_empty()
            || label.len() > 255
            || matches!(text, "." | "..")
            || text.chars().any(|c| c == '/' || c.is_control())
        {
            return Err(Error::InvalidInput("invalid volume label"));
        }
        let mut bytes = [0; 255];
        bytes[..label.len()].copy_from_slice(label);
        Ok(Self {
            len: label.len() as u8,
            bytes,
        })
    }

    /// The label bytes, valid UTF-8.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// The label text.
    pub fn as_str(&self) -> &str {
        // `new` accepted only UTF-8.
        str::from_utf8(self.as_bytes()).unwrap_or_default()
    }
}

impl core::fmt::Debug for Label {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.as_str().fmt(f)
    }
}

/// The tree a page belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TreeKind {
    /// Inodes, directory entries, extents, and checksum groups.
    Catalog = 1,
    /// Allocation bitmap groups.
    Allocation = 2,
    /// Retired ranges, detached-tree jobs, and orphan markers.
    Cleanup = 3,
    /// Available metadata slots.
    Workspace = 4,
}

/// A validated tree page borrowed from its bytes.
pub struct PageView<'a> {
    /// Page level; 0 for leaves.
    pub level: u8,
    /// Subtree data-block total.
    pub data_blocks: u64,
    count: usize,
    payload: &'a [u8],
}

impl<'a> PageView<'a> {
    /// Number of records on the page.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the page holds no records, as only an empty tree's root may.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Length of the encoded record payload in bytes (including 4-byte record headers).
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// The page's records in key order. `decode_page` validated the layout,
    /// so iteration cannot fail.
    pub fn records(&self) -> Records<'a> {
        Records {
            payload: self.payload,
            remaining: self.count,
        }
    }
}

impl<'a> PageView<'a> {
    /// The index of the last record whose key is at most `key` in `order`,
    /// and the records from it on; `None` when every key is greater.
    ///
    /// `offsets` is kept for API compatibility; the search scans forward in
    /// small strides and bisects only the matching stride without indexing
    /// the whole page.
    pub fn floor_record(
        &self,
        key: &[u8],
        order: impl Fn(&[u8], &[u8]) -> core::cmp::Ordering,
        _offsets: &mut [u16],
    ) -> Option<(usize, Records<'a>)> {
        const STRIDE: usize = 8;
        if self.count == 0 {
            return None;
        }
        let payload = self.payload;
        let len = payload.len();
        let mut pos = 0usize;
        let mut index = 0usize;
        let mut prev_pos = 0usize;
        let mut has_prev = false;
        // Positions of records in the current stride window [window_start..].
        let mut window = [0usize; STRIDE];

        while index < self.count {
            let step = (self.count - index).min(STRIDE);
            let mut cursor = pos;
            let mut last_key_start = 0usize;
            let mut last_key_end = 0usize;
            for slot in &mut window[..step] {
                if cursor + 4 > len {
                    return None;
                }
                let hdr = u32::from_le_bytes([
                    payload[cursor],
                    payload[cursor + 1],
                    payload[cursor + 2],
                    payload[cursor + 3],
                ]);
                let key_bytes = (hdr & 0xFFFF) as usize;
                let value_bytes = (hdr >> 16) as usize;
                let key_start = cursor + 4;
                let key_end = key_start + key_bytes;
                let next = key_end + value_bytes;
                if next > len {
                    return None;
                }
                *slot = cursor;
                last_key_start = key_start;
                last_key_end = key_end;
                cursor = next;
            }
            // Test the last record in this stride window.
            let probe = &payload[last_key_start..last_key_end];
            match order(probe, key) {
                core::cmp::Ordering::Less => {
                    prev_pos = window[step - 1];
                    has_prev = true;
                    index += step;
                    pos = cursor;
                }
                core::cmp::Ordering::Equal => {
                    let hit = index + step - 1;
                    let off = window[step - 1];
                    return Some((
                        hit,
                        Records {
                            payload: &payload[off..],
                            remaining: self.count - hit,
                        },
                    ));
                }
                core::cmp::Ordering::Greater => {
                    // Binary search within window[0..step - 1] (last element is > key).
                    let mut low = 0usize;
                    let mut high = step - 1;
                    while low < high {
                        let mid = (low + high) / 2;
                        let off = window[mid];
                        let key_bytes =
                            usize::from(u16::from_le_bytes([payload[off], payload[off + 1]]));
                        let found = &payload[off + 4..off + 4 + key_bytes];
                        if order(found, key) == core::cmp::Ordering::Greater {
                            high = mid;
                        } else {
                            low = mid + 1;
                        }
                    }
                    if low == 0 {
                        if !has_prev {
                            return None;
                        }
                        let hit = index - 1;
                        return Some((
                            hit,
                            Records {
                                payload: &payload[prev_pos..],
                                remaining: self.count - hit,
                            },
                        ));
                    }
                    let hit = index + low - 1;
                    let off = window[low - 1];
                    return Some((
                        hit,
                        Records {
                            payload: &payload[off..],
                            remaining: self.count - hit,
                        },
                    ));
                }
            }
        }
        if !has_prev {
            return None;
        }
        let hit = self.count - 1;
        Some((
            hit,
            Records {
                payload: &payload[prev_pos..],
                remaining: 1,
            },
        ))
    }
}

/// Iterator over the records of a validated page.
#[derive(Clone)]
pub struct Records<'a> {
    payload: &'a [u8],
    remaining: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let (key, value, rest) = split_record(self.payload)?;
        self.payload = rest;
        self.remaining -= 1;
        Some((key, value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Records<'_> {}

/// The key, value, and remaining payload of the record at the start of
/// `payload`, or `None` when the lengths run past it.
fn split_record(payload: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let key_bytes = usize::from(u16::from_le_bytes([*payload.first()?, *payload.get(1)?]));
    let value_bytes = usize::from(u16::from_le_bytes([*payload.get(2)?, *payload.get(3)?]));
    let rest = payload.get(4..)?;
    let (key, rest) = rest.split_at_checked(key_bytes)?;
    let (value, rest) = rest.split_at_checked(value_bytes)?;
    Some((key, value, rest))
}

/// Whether a violation is the caller's error or on-disk corruption.
#[derive(Clone, Copy)]
pub enum Validation {
    /// Checking a request before it is written.
    Input,
    /// Checking bytes read from disk.
    Disk,
}

#[derive(Clone, Copy)]
struct RecordValidation {
    kind: TreeKind,
    page_kind: u8,
    page_generation: u64,
    blocks: u64,
    mode: Validation,
}

fn violation(mode: Validation, reason: &'static str) -> Error {
    match mode {
        Validation::Input => Error::InvalidInput(reason),
        Validation::Disk => Error::Corrupt(reason),
    }
}

/// Check a timestamp against the 1601 through 9999 range.
pub fn validate_timestamp_range(seconds: i64, nanos: u32, mode: Validation) -> Result<()> {
    if !(-11_644_473_600..=253_402_300_799).contains(&seconds) {
        return Err(violation(mode, "timestamp seconds out of range"));
    }
    if nanos > 999_999_999 {
        return Err(violation(mode, "timestamp nanoseconds out of range"));
    }
    Ok(())
}

/// The CRC stored in checksum-group `slot`, or `None` for a hole. The group
/// must be a validated record; slots after its last present one are not stored.
pub fn checksum_slot(group: &[u8], slot: usize) -> Result<Option<u32>> {
    if slot >= 256 || group.len() < 32 {
        return Err(Error::Corrupt("checksum group slot"));
    }
    if group[slot / 8] & (1 << (slot % 8)) == 0 {
        return Ok(None);
    }
    let bytes = group
        .get(32 + slot * 4..36 + slot * 4)
        .ok_or(Error::Corrupt("checksum group slot"))?;
    Ok(Some(u32::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3],
    ])))
}

/// The stored form of `group`: its bitmap and the slots through the last
/// present one (FORMAT.md, "Packed checksum group"). Callers remove a group
/// with no present slot instead of storing it.
pub fn compact_group(group: &[u8; CHECKSUM_GROUP_BYTES]) -> &[u8] {
    let stored = group[..32]
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |index| {
            index * 8 + 8 - group[index].leading_zeros() as usize
        });
    &group[..32 + 4 * stored]
}

/// A stored group padded back to the full 1,056-byte form that writes edit.
pub fn expand_group(value: &[u8]) -> [u8; CHECKSUM_GROUP_BYTES] {
    let mut group = [0; CHECKSUM_GROUP_BYTES];
    let len = value.len().min(CHECKSUM_GROUP_BYTES);
    group[..len].copy_from_slice(&value[..len]);
    group
}

/// Set or clear one slot of a checksum group in its full in-memory form.
pub fn set_checksum_slot(group: &mut [u8; CHECKSUM_GROUP_BYTES], slot: usize, crc: Option<u32>) {
    let mask = 1 << (slot % 8);
    if crc.is_some() {
        group[slot / 8] |= mask;
    } else {
        group[slot / 8] &= !mask;
    }
    group[32 + slot * 4..36 + slot * 4].copy_from_slice(&crc.unwrap_or(0).to_le_bytes());
}

fn read_array<const N: usize>(
    bytes: &[u8],
    offset: usize,
    reason: &'static str,
) -> Result<[u8; N]> {
    let end = offset.checked_add(N).ok_or(Error::Corrupt(reason))?;
    let slice = bytes.get(offset..end).ok_or(Error::Corrupt(reason))?;
    slice.try_into().map_err(|_| Error::Corrupt(reason))
}

/// Little-endian `u16` at `offset`, or corruption `reason`.
pub fn read_u16_le(bytes: &[u8], offset: usize, reason: &'static str) -> Result<u16> {
    Ok(u16::from_le_bytes(read_array(bytes, offset, reason)?))
}

/// Little-endian `u32` at `offset`, or corruption `reason`.
pub fn read_u32_le(bytes: &[u8], offset: usize, reason: &'static str) -> Result<u32> {
    Ok(u32::from_le_bytes(read_array(bytes, offset, reason)?))
}

/// Little-endian `u64` at `offset`, or corruption `reason`.
pub fn read_u64_le(bytes: &[u8], offset: usize, reason: &'static str) -> Result<u64> {
    Ok(u64::from_le_bytes(read_array(bytes, offset, reason)?))
}

fn put_u16_le(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32_le(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64_le(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_ref(bytes: &mut [u8], offset: usize, reference: TreeRef) {
    put_u64_le(bytes, offset, reference.block);
    put_u64_le(bytes, offset + 8, reference.generation);
}

fn read_ref(bytes: &[u8], offset: usize, reason: &'static str) -> Result<TreeRef> {
    Ok(TreeRef {
        block: read_u64_le(bytes, offset, reason)?,
        generation: read_u64_le(bytes, offset + 8, reason)?,
    })
}

/// Whether every byte is zero.
#[inline]
pub fn all_zero(bytes: &[u8]) -> bool {
    let (blocks, rest) = bytes.as_chunks::<32>();
    let mut acc0 = 0u64;
    let mut acc1 = 0u64;
    let mut acc2 = 0u64;
    let mut acc3 = 0u64;
    for block in blocks {
        let (words, _) = block.as_chunks::<8>();
        acc0 |= u64::from_ne_bytes(words[0]);
        acc1 |= u64::from_ne_bytes(words[1]);
        acc2 |= u64::from_ne_bytes(words[2]);
        acc3 |= u64::from_ne_bytes(words[3]);
    }
    let mut acc = acc0 | acc1 | acc2 | acc3;
    let (words, tail) = rest.as_chunks::<8>();
    for word in words {
        acc |= u64::from_ne_bytes(*word);
    }
    let mut tail_acc = 0u8;
    for &byte in tail {
        tail_acc |= byte;
    }
    acc == 0 && tail_acc == 0
}

/// Whether `block` is the root of either workspace bank.
pub fn is_bank_root(block: u64, blocks: u64) -> bool {
    blocks >= 1024 && (block == 32 || block == blocks - 96)
}

/// Whether `block` lies in either workspace bank.
pub fn is_bank_block(block: u64, blocks: u64) -> bool {
    blocks >= 1024 && ((32..96).contains(&block) || (blocks - 96..blocks - 32).contains(&block))
}

fn validate_blocks(blocks: u64, mode: Validation) -> Result<()> {
    if blocks < RESERVED_TOTAL_BLOCKS {
        return Err(violation(mode, "device has no usable block range"));
    }
    Ok(())
}

fn is_nonreserved_block(block: u64, blocks: u64) -> bool {
    block >= RESERVED_BLOCKS && blocks >= RESERVED_TOTAL_BLOCKS && block < blocks - RESERVED_BLOCKS
}

fn validate_tree_ref(reference: TreeRef, blocks: u64, mode: Validation) -> Result<()> {
    validate_blocks(blocks, mode)?;
    if reference.generation == 0 || !is_nonreserved_block(reference.block, blocks) {
        return Err(violation(mode, "invalid tree reference"));
    }
    Ok(())
}

fn validate_page_ref(
    reference: TreeRef,
    kind: TreeKind,
    blocks: u64,
    mode: Validation,
) -> Result<()> {
    validate_blocks(blocks, mode)?;
    validate_page_ref_unchecked_blocks(reference, kind, blocks, mode)
}

#[inline]
fn validate_page_ref_unchecked_blocks(
    reference: TreeRef,
    kind: TreeKind,
    blocks: u64,
    mode: Validation,
) -> Result<()> {
    if kind != TreeKind::Workspace {
        if reference.generation == 0 || !is_nonreserved_block(reference.block, blocks) {
            return Err(violation(mode, "invalid tree reference"));
        }
        return Ok(());
    }
    if reference.generation == 0 || !is_bank_block(reference.block, blocks) {
        return Err(violation(mode, "invalid workspace page reference"));
    }
    Ok(())
}

fn validate_workspace_key(key: &[u8], blocks: u64, mode: Validation) -> Result<()> {
    let block = u64::from_be_bytes(
        key.try_into()
            .map_err(|_| violation(mode, "workspace key length"))?,
    );
    if !is_nonreserved_block(block, blocks) {
        return Err(violation(mode, "invalid workspace block"));
    }
    Ok(())
}

/// A workspace leaf record is a run: the first block as the key, and the
/// number of consecutive slots it covers as a four-byte value. The nonreserved
/// region is one interval, so checking the run's last block is enough.
fn validate_workspace_run(key: &[u8], value: &[u8], blocks: u64, mode: Validation) -> Result<()> {
    validate_workspace_key(key, blocks, mode)?;
    let first = u64::from_be_bytes(
        key.try_into()
            .map_err(|_| violation(mode, "workspace key length"))?,
    );
    let count = u32::from_le_bytes(
        value
            .try_into()
            .map_err(|_| violation(mode, "workspace run length"))?,
    );
    let last = u64::from(count)
        .checked_sub(1)
        .and_then(|span| first.checked_add(span))
        .ok_or_else(|| violation(mode, "invalid workspace run length"))?;
    if !is_nonreserved_block(last, blocks) {
        return Err(violation(mode, "workspace run leaves the volume"));
    }
    Ok(())
}

fn validate_uuid(uuid: &[u8; 16], mode: Validation) -> Result<()> {
    if all_zero(uuid) {
        return Err(violation(mode, "zero volume UUID"));
    }
    Ok(())
}

fn validate_root_slot(slot: u64, blocks: u64, mode: Validation) -> Result<()> {
    validate_blocks(blocks, mode)?;
    let root_b = blocks
        .checked_sub(257)
        .ok_or_else(|| violation(mode, "invalid root slot"))?;
    if slot != 256 && slot != root_b {
        return Err(violation(mode, "invalid root slot"));
    }
    Ok(())
}

fn validate_root_fields(root: &Root, slot: u64, blocks: u64, mode: Validation) -> Result<()> {
    validate_blocks(blocks, mode)?;
    validate_root_slot(slot, blocks, mode)?;
    validate_uuid(&root.uuid, mode)?;
    if root.revision != REVISION && root.revision != LEGACY_REVISION {
        return Err(violation(mode, "unsupported root revision"));
    }
    if root.generation == 0 || root.blocks != blocks {
        return Err(violation(mode, "invalid root generation or geometry"));
    }
    if root.workspace_cursor >= blocks.div_ceil(ALLOCATION_GROUP_BLOCKS) {
        return Err(violation(mode, "workspace scan cursor exceeds geometry"));
    }
    validate_tree_ref(root.catalog, blocks, mode)?;
    validate_tree_ref(root.allocation, blocks, mode)?;
    validate_tree_ref(root.cleanup, blocks, mode)?;
    validate_page_ref(root.workspace, TreeKind::Workspace, blocks, mode)?;
    if !is_bank_root(root.workspace.block, blocks) || root.workspace.generation > root.generation {
        return Err(violation(mode, "invalid workspace root"));
    }
    if root.catalog.block == root.allocation.block
        || root.catalog.block == root.cleanup.block
        || root.allocation.block == root.cleanup.block
    {
        return Err(violation(mode, "root tree references share a block"));
    }
    if root.catalog.generation > root.generation
        || root.allocation.generation > root.generation
        || root.cleanup.generation > root.generation
    {
        return Err(violation(mode, "root tree generation is newer than root"));
    }
    if !(2..=MAX_ID).contains(&root.next_object) {
        return Err(violation(mode, "invalid next object ID"));
    }
    if !(1..=MAX_ID).contains(&root.next_job) {
        return Err(violation(mode, "invalid next cleanup-job ID"));
    }
    let allocatable = blocks - RESERVED_TOTAL_BLOCKS - 3;
    if root.free_blocks > allocatable {
        return Err(violation(mode, "free block count exceeds geometry"));
    }
    Ok(())
}

impl Root {
    /// Decode and validate the root in `slot` of a device of `blocks` blocks.
    pub fn decode(bytes: &[u8], slot: u64, blocks: u64) -> Result<Self> {
        if bytes.len() != BLOCK_BYTES {
            return Err(Error::Corrupt("root page length"));
        }
        if blocks < RESERVED_TOTAL_BLOCKS {
            return Err(Error::InvalidGeometry);
        }
        validate_root_slot(slot, blocks, Validation::Input)?;

        let stored_crc = read_u32_le(bytes, 4092, "root checksum")?;
        if crc32c_with_zero(bytes, 4092, BLOCK_BYTES) != stored_crc {
            return Err(Error::Corrupt("root checksum"));
        }
        if bytes[0..8] != *ROOT_MAGIC {
            return Err(Error::Corrupt("root magic"));
        }

        let revision = read_u32_le(bytes, 8, "root revision")?;
        let revision = match u16::try_from(revision) {
            Ok(revision @ (REVISION | LEGACY_REVISION)) => revision,
            _ => return Err(Error::UnsupportedFormat),
        };
        if read_u32_le(bytes, 12, "root record bytes")? != BLOCK_BYTES as u32
            || read_u32_le(bytes, 16, "root allocation bytes")? != ALLOCATION_BYTES
            || read_u32_le(bytes, 20, "root checksum-unit bytes")? != (UNIT_BYTES as u32)
        {
            return Err(Error::Corrupt("root envelope"));
        }
        // A zero label length means the volume is unnamed.
        let length = usize::from(read_u16_le(bytes, 184, "root label length")?);
        if length > 255 {
            return Err(Error::Corrupt("root label length"));
        }
        if !all_zero(&bytes[186 + length..4092]) {
            return Err(Error::Corrupt("root label padding"));
        }
        let label = if length == 0 {
            None
        } else {
            str::from_utf8(&bytes[186..186 + length])
                .map_err(|_| Error::Corrupt("root label UTF-8"))?;
            Some(
                Label::new(&bytes[186..186 + length])
                    .map_err(|_| Error::Corrupt("invalid root label"))?,
            )
        };

        let uuid = read_array(bytes, 24, "root UUID")?;
        let self_block = read_u64_le(bytes, 40, "root self block")?;
        let generation = read_u64_le(bytes, 48, "root generation")?;
        let device_blocks = read_u64_le(bytes, 56, "root device blocks")?;
        let catalog = read_ref(bytes, 64, "root catalog reference")?;
        let allocation = read_ref(bytes, 80, "root allocation reference")?;
        let cleanup = read_ref(bytes, 96, "root cleanup reference")?;
        let next_object = read_u64_le(bytes, 112, "root next object")?;
        let free_blocks = read_u64_le(bytes, 120, "root free blocks")?;
        let feature_bits = read_u64_le(bytes, 128, "root feature bits")?;
        let filename_profile = read_u32_le(bytes, 136, "root filename profile")?;
        let state_flags = read_u32_le(bytes, 140, "root state flags")?;
        let maintenance_reserve = read_u64_le(bytes, 144, "root maintenance reserve")?;
        let next_job = read_u64_le(bytes, 152, "root next job")?;

        if feature_bits != 0 || filename_profile != 2 || state_flags != 0 {
            return Err(Error::UnsupportedFormat);
        }
        if self_block != slot || device_blocks != blocks {
            return Err(Error::Corrupt("root identity or geometry"));
        }
        if maintenance_reserve != MAINTENANCE_RESERVE {
            return Err(Error::Corrupt("root maintenance reserve"));
        }

        let workspace = read_ref(bytes, 160, "root workspace reference")?;
        let root = Root {
            label,
            uuid,
            revision,
            generation,
            blocks: device_blocks,
            catalog,
            allocation,
            cleanup,
            next_object,
            free_blocks,
            next_job,
            workspace,
            workspace_cursor: read_u64_le(bytes, 176, "workspace scan cursor")?,
        };
        validate_root_fields(&root, slot, blocks, Validation::Disk)?;
        Ok(root)
    }

    /// Encode this root for `slot` of a device of `blocks` blocks into `page`.
    pub fn encode(&self, slot: u64, blocks: u64, page: &mut [u8; BLOCK_BYTES]) -> Result<()> {
        if blocks < RESERVED_TOTAL_BLOCKS {
            return Err(Error::InvalidGeometry);
        }
        validate_root_fields(self, slot, blocks, Validation::Input)?;

        page.fill(0);
        page[0..8].copy_from_slice(ROOT_MAGIC);
        put_u32_le(page, 8, u32::from(self.revision));
        put_u32_le(page, 12, BLOCK_BYTES as u32);
        put_u32_le(page, 16, ALLOCATION_BYTES);
        put_u32_le(page, 20, UNIT_BYTES as u32);
        page[24..40].copy_from_slice(&self.uuid);
        put_u64_le(page, 40, slot);
        put_u64_le(page, 48, self.generation);
        put_u64_le(page, 56, self.blocks);
        put_ref(page, 64, self.catalog);
        put_ref(page, 80, self.allocation);
        put_ref(page, 96, self.cleanup);
        put_u64_le(page, 112, self.next_object);
        put_u64_le(page, 120, self.free_blocks);
        put_u32_le(page, 136, 2);
        put_u32_le(page, 140, 0);
        put_u64_le(page, 144, MAINTENANCE_RESERVE);
        put_u64_le(page, 152, self.next_job);
        put_ref(page, 160, self.workspace);
        put_u64_le(page, 176, self.workspace_cursor);
        if let Some(label) = &self.label {
            let bytes = label.as_bytes();
            put_u16_le(page, 184, bytes.len() as u16);
            page[186..186 + bytes.len()].copy_from_slice(bytes);
        }
        let crc = crc32c(page);
        put_u32_le(page, 4092, crc);
        Ok(())
    }
}

fn tree_kind_value(kind: TreeKind) -> u8 {
    kind as u8
}

/// Fill `page` for [`CLEAN_BLOCK`]: the volume was unmounted cleanly at `generation`.
pub fn encode_clean_page(uuid: &[u8; 16], generation: u64, page: &mut [u8; BLOCK_BYTES]) {
    page.fill(0);
    page[0..8].copy_from_slice(CLEAN_MAGIC);
    page[8..24].copy_from_slice(uuid);
    put_u64_le(page, 24, generation);
}

/// Whether `page`, from [`CLEAN_BLOCK`], records a clean unmount of exactly
/// this generation. Any later publication, by any version, makes it stale.
pub fn is_clean_page(page: &[u8], uuid: &[u8; 16], generation: u64) -> bool {
    page.len() == BLOCK_BYTES
        && page[0..8] == *CLEAN_MAGIC
        && page[8..24] == *uuid
        && page[24..32] == generation.to_le_bytes()
        && all_zero(&page[32..])
}

/// Check an object or job ID.
pub fn validate_owner_id(owner: u64, mode: Validation) -> Result<()> {
    if !(1..MAX_ID).contains(&owner) {
        return Err(violation(mode, "invalid object ID"));
    }
    Ok(())
}

#[inline]
fn key_ge(a: &[u8], b: &[u8]) -> bool {
    if a.len() >= 8 && b.len() >= 8 {
        let x = u64::from_be_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
        let y = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        if x != y {
            return x > y;
        }
        return a[8..] >= b[8..];
    }
    a >= b
}

#[inline]
fn validate_catalog_key(key: &[u8], mode: Validation) -> Result<u8> {
    if key.len() < 9 {
        return Err(violation(mode, "catalog key is too short"));
    }
    let owner = u64::from_be_bytes([
        key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7],
    ]);
    validate_owner_id(owner, mode)?;
    let kind = key[8];
    match kind {
        1 if key.len() == 9 => Ok(kind),
        2 if (10..=774).contains(&key.len())
            && (key[9..].is_ascii() || str::from_utf8(&key[9..]).is_ok()) =>
        {
            Ok(kind)
        }
        3 | 4 if key.len() == 17 => Ok(kind),
        _ => Err(violation(mode, "invalid catalog key")),
    }
}

/// A symlink target is 1 through `MAX_SYMLINK_TARGET` bytes of UTF-8 without
/// NUL. It is stored verbatim: the host resolves it, CarryFS never does.
pub fn validate_symlink_target(target: &[u8], mode: Validation) -> Result<()> {
    if target.len() > MAX_SYMLINK_TARGET {
        return Err(match mode {
            Validation::Input => Error::TooLong("symlink target is too long"),
            Validation::Disk => Error::Corrupt("symlink target is too long"),
        });
    }
    if target.is_empty() || target.contains(&0) || str::from_utf8(target).is_err() {
        return Err(violation(mode, "invalid symlink target"));
    }
    Ok(())
}

/// Check an inode record value.
pub fn validate_inode(value: &[u8], blocks: u64, mode: Validation) -> Result<()> {
    if value.len() < 128 {
        return Err(violation(mode, "invalid inode length"));
    }
    let fixed: &[u8; 128] = match value[..128].try_into() {
        Ok(arr) => arr,
        Err(_) => return Err(violation(mode, "invalid inode length")),
    };
    let object_type = fixed[0];
    if !(1..=3).contains(&object_type) {
        return Err(violation(mode, "invalid inode type"));
    }
    // A symlink's target follows the fixed 128 bytes; other inodes end there.
    if object_type != 3 && value.len() != 128 {
        return Err(violation(mode, "invalid inode length"));
    }
    // Check reserved bytes 92..128 directly with 4 u64 loads + 1 u32 load.
    let res_tail = u64::from_ne_bytes([
        fixed[92], fixed[93], fixed[94], fixed[95], fixed[96], fixed[97], fixed[98], fixed[99],
    ]) | u64::from_ne_bytes([
        fixed[100], fixed[101], fixed[102], fixed[103], fixed[104], fixed[105], fixed[106],
        fixed[107],
    ]) | u64::from_ne_bytes([
        fixed[108], fixed[109], fixed[110], fixed[111], fixed[112], fixed[113], fixed[114],
        fixed[115],
    ]) | u64::from_ne_bytes([
        fixed[116], fixed[117], fixed[118], fixed[119], fixed[120], fixed[121], fixed[122],
        fixed[123],
    ]) | u64::from(u32::from_ne_bytes([
        fixed[124], fixed[125], fixed[126], fixed[127],
    ]));
    // Flag bit 0 marks an orphan. Only a symlink may set bit 1, its Windows
    // link kind is recorded, and then bit 2, that kind is directory.
    if fixed[1] & !7 != 0
        || (fixed[1] & 6 != 0 && object_type != 3)
        || fixed[1] & 6 == 4
        || (fixed[5] | fixed[6] | fixed[7]) != 0
        || res_tail != 0
    {
        return Err(violation(mode, "invalid inode flags or reserved bytes"));
    }
    // Only a linked file or symlink has extra links.
    let links = u32::from_le_bytes([fixed[88], fixed[89], fixed[90], fixed[91]]);
    if links > MAX_EXTRA_LINKS || (links != 0 && (object_type == 2 || fixed[1] & 1 != 0)) {
        return Err(violation(mode, "invalid inode extra links"));
    }
    // A mode is zero (the type's default) or bit 15 and nine permission
    // bits. A symlink has none.
    let mode_bits = u16::from_le_bytes([fixed[INODE_MODE], fixed[INODE_MODE + 1]]);
    if (mode_bits != 0 && mode_bits & 0xFE00 != MODE_RECORDED)
        || (object_type == 3 && mode_bits != 0)
        || fixed[INODE_ATTRIBUTES] & !ATTRIBUTE_HIDDEN != 0
    {
        return Err(violation(mode, "invalid inode mode or attributes"));
    }
    let parent = u64::from_le_bytes([
        fixed[8], fixed[9], fixed[10], fixed[11], fixed[12], fixed[13], fixed[14], fixed[15],
    ]);
    let size = u64::from_le_bytes([
        fixed[16], fixed[17], fixed[18], fixed[19], fixed[20], fixed[21], fixed[22], fixed[23],
    ]);
    let allocated = u64::from_le_bytes([
        fixed[24], fixed[25], fixed[26], fixed[27], fixed[28], fixed[29], fixed[30], fixed[31],
    ]);
    let children = u64::from_le_bytes([
        fixed[32], fixed[33], fixed[34], fixed[35], fixed[36], fixed[37], fixed[38], fixed[39],
    ]);
    validate_owner_id(parent, mode)?;
    if size > MAX_FILE_BYTES || allocated > blocks || children > MAX_ID {
        return Err(violation(mode, "inode range"));
    }
    if (object_type == 2 && (size != 0 || allocated != 0))
        || (object_type == 1 && children != 0)
        || (object_type == 3
            && (allocated != 0 || children != 0 || size != (value.len() - 128) as u64))
    {
        return Err(violation(mode, "inode type-specific fields"));
    }
    if object_type == 3 {
        validate_symlink_target(&value[128..], mode)?;
    }
    // Validate all three 16-byte timestamps (offsets 40, 56, 72) in one pass.
    let ts_res = u32::from_ne_bytes([fixed[52], fixed[53], fixed[54], fixed[55]])
        | u32::from_ne_bytes([fixed[68], fixed[69], fixed[70], fixed[71]])
        | u32::from_ne_bytes([fixed[84], fixed[85], fixed[86], fixed[87]]);
    if ts_res != 0 {
        return Err(violation(mode, "timestamp reserved bytes"));
    }
    let s0 = i64::from_le_bytes([
        fixed[40], fixed[41], fixed[42], fixed[43], fixed[44], fixed[45], fixed[46], fixed[47],
    ]);
    let n0 = u32::from_le_bytes([fixed[48], fixed[49], fixed[50], fixed[51]]);
    let s1 = i64::from_le_bytes([
        fixed[56], fixed[57], fixed[58], fixed[59], fixed[60], fixed[61], fixed[62], fixed[63],
    ]);
    let n1 = u32::from_le_bytes([fixed[64], fixed[65], fixed[66], fixed[67]]);
    let s2 = i64::from_le_bytes([
        fixed[72], fixed[73], fixed[74], fixed[75], fixed[76], fixed[77], fixed[78], fixed[79],
    ]);
    let n2 = u32::from_le_bytes([fixed[80], fixed[81], fixed[82], fixed[83]]);
    validate_timestamp_range(s0, n0, mode)?;
    validate_timestamp_range(s1, n1, mode)?;
    validate_timestamp_range(s2, n2, mode)?;
    Ok(())
}

/// Check a directory-entry record value.
pub fn validate_directory_entry(value: &[u8], mode: Validation) -> Result<()> {
    if value.len() < 12 {
        return Err(violation(mode, "directory entry is too short"));
    }
    let target = u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]);
    validate_owner_id(target, mode)?;
    if !(1..=3).contains(&value[8]) {
        return Err(violation(mode, "invalid directory entry type"));
    }
    if value[9] != 0 {
        return Err(violation(mode, "directory entry reserved byte"));
    }
    let name_bytes = usize::from(u16::from_le_bytes([value[10], value[11]]));
    if !(1..=255).contains(&name_bytes)
        || value.len() != 12 + name_bytes
        || (!value[12..].is_ascii() && str::from_utf8(&value[12..]).is_err())
    {
        return Err(violation(mode, "invalid directory entry name"));
    }
    Ok(())
}

/// Check an extent record; returns its block count.
pub fn validate_extent(key: &[u8], value: &[u8], blocks: u64, mode: Validation) -> Result<u64> {
    if key.len() < 17 {
        return Err(violation(mode, "extent logical start"));
    }
    let logical_start = u64::from_be_bytes([
        key[9], key[10], key[11], key[12], key[13], key[14], key[15], key[16],
    ]);
    if value.len() != 16 {
        return Err(violation(mode, "invalid extent length"));
    }
    let physical_start = u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]);
    let count = u64::from(u32::from_le_bytes([
        value[8], value[9], value[10], value[11],
    ]));
    let reserved = u32::from_le_bytes([value[12], value[13], value[14], value[15]]);
    let physical_end = physical_start
        .checked_add(count)
        .ok_or_else(|| violation(mode, "extent physical range"))?;
    let logical_end = logical_start
        .checked_add(count)
        .ok_or_else(|| violation(mode, "extent logical range"))?;
    if count == 0
        || reserved & !EXTENT_UNWRITTEN != 0
        || logical_end > MAX_LOGICAL_BLOCK
        || !is_nonreserved_block(physical_start, blocks)
        || physical_end > blocks - RESERVED_BLOCKS
    {
        return Err(violation(mode, "invalid extent range"));
    }
    Ok(count)
}

/// Check a packed checksum-group record.
pub fn validate_checksum_group(key: &[u8], value: &[u8], mode: Validation) -> Result<()> {
    if key.len() < 17 {
        return Err(violation(mode, "checksum group index"));
    }
    let group = u64::from_be_bytes([
        key[9], key[10], key[11], key[12], key[13], key[14], key[15], key[16],
    ]);
    if group > MAX_CHECKSUM_GROUP {
        return Err(violation(mode, "invalid checksum group"));
    }
    // Fast path for single-unit files (32-byte bitmap + 4-byte CRC):
    // bit 0 is set and bits 1..255 are all zero, leaving no holes to inspect.
    if value.len() == 36 {
        let w0 = u64::from_le_bytes([
            value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
        ]);
        let w1 = u64::from_ne_bytes([
            value[8], value[9], value[10], value[11], value[12], value[13], value[14], value[15],
        ]);
        let w2 = u64::from_ne_bytes([
            value[16], value[17], value[18], value[19], value[20], value[21], value[22], value[23],
        ]);
        let w3 = u64::from_ne_bytes([
            value[24], value[25], value[26], value[27], value[28], value[29], value[30], value[31],
        ]);
        if w0 == 1 && (w1 | w2 | w3) == 0 {
            return Ok(());
        }
        return Err(violation(mode, "checksum group is not compact"));
    }
    if !(36..=CHECKSUM_GROUP_BYTES).contains(&value.len()) || !(value.len() - 32).is_multiple_of(4)
    {
        return Err(violation(mode, "invalid checksum group"));
    }
    // The record ends at its last present slot, so that slot's bit is set and
    // no bit above it is: one encoding per group, and never an empty one.
    let last = (value.len() - 32) / 4 - 1;
    let (byte, bit) = (last / 8, last % 8);
    if value[byte] >> bit != 1 || !all_zero(&value[byte + 1..32]) {
        return Err(violation(mode, "checksum group is not compact"));
    }
    // Each bitmap byte covers eight four-byte checksum slots; the slots of a
    // partially stored last byte are checked one at a time.
    let (whole, tail) = value[32..].as_chunks::<32>();
    if !tail.is_empty() {
        let present = value[whole.len()];
        let tail_slots = tail.as_chunks::<4>().0;
        let mask = ((1u16 << tail_slots.len()) - 1) as u8;
        let mut holes = !present & mask;
        while holes != 0 {
            let slot = holes.trailing_zeros() as usize;
            holes &= holes - 1;
            if tail_slots[slot] != [0; 4] {
                return Err(violation(mode, "hole checksum is nonzero"));
            }
        }
    }
    for (&present, checksums) in value[..32].iter().zip(whole) {
        if present == 0xFF {
            continue;
        }
        if present == 0 {
            if !all_zero(checksums) {
                return Err(violation(mode, "hole checksum is nonzero"));
            }
        } else {
            let slots = checksums.as_chunks::<4>().0;
            let mut holes = !present;
            while holes != 0 {
                let slot = holes.trailing_zeros() as usize;
                holes &= holes - 1;
                if slots[slot] != [0; 4] {
                    return Err(violation(mode, "hole checksum is nonzero"));
                }
            }
        }
    }
    Ok(())
}

fn allocation_group_count(blocks: u64) -> Result<u64> {
    blocks
        .checked_add(ALLOCATION_GROUP_BLOCKS - 1)
        .map(|rounded| rounded / ALLOCATION_GROUP_BLOCKS)
        .ok_or(Error::Corrupt("allocation group range"))
}

fn validate_allocation_group(
    key: &[u8],
    value: &[u8],
    blocks: u64,
    mode: Validation,
) -> Result<()> {
    if key.len() != 8 || value.len() != ALLOCATION_GROUP_BYTES {
        return Err(violation(mode, "invalid allocation group"));
    }
    let group = u64::from_be_bytes(
        key.try_into()
            .map_err(|_| violation(mode, "allocation group index"))?,
    );
    if group
        >= allocation_group_count(blocks).map_err(|_| violation(mode, "allocation group index"))?
    {
        return Err(violation(mode, "allocation group index out of range"));
    }
    let free = |block: u64| {
        value[(block % ALLOCATION_GROUP_BLOCKS / 8) as usize] & (1 << (block % 8)) == 0
    };
    if reserved_group_blocks(group, blocks).any(free) {
        return Err(violation(mode, "reserved allocation bit is free"));
    }
    Ok(())
}

/// The blocks of allocation group `group` that can never be allocated: those
/// in the reserved bands at both ends of the volume and those past its end.
/// Only the first and last groups have any, so the groups between them cost
/// their callers nothing per block.
pub fn reserved_group_blocks(group: u64, blocks: u64) -> impl Iterator<Item = u64> {
    let first = group.saturating_mul(ALLOCATION_GROUP_BLOCKS);
    let end = first.saturating_add(ALLOCATION_GROUP_BLOCKS);
    let tail = blocks.saturating_sub(RESERVED_BLOCKS).max(first);
    (first..end.min(RESERVED_BLOCKS)).chain(tail..end)
}

fn validate_cleanup_key_value(
    key: &[u8],
    value: &[u8],
    blocks: u64,
    page_generation: u64,
    mode: Validation,
) -> Result<()> {
    if key.len() != 9 && key.len() != 17 {
        return Err(violation(mode, "invalid cleanup key length"));
    }
    match key[0] {
        1 => {
            if key.len() != 17 || value.len() != 8 {
                return Err(violation(mode, "invalid retirement record"));
            }
            let generation = u64::from_be_bytes(
                key[1..9]
                    .try_into()
                    .map_err(|_| violation(mode, "retirement generation"))?,
            );
            let first_block = u64::from_be_bytes(
                key[9..17]
                    .try_into()
                    .map_err(|_| violation(mode, "retirement first block"))?,
            );
            let count = u64::from(u32::from_le_bytes(
                value[0..4]
                    .try_into()
                    .map_err(|_| violation(mode, "retirement count"))?,
            ));
            let reserved = u32::from_le_bytes(
                value[4..8]
                    .try_into()
                    .map_err(|_| violation(mode, "retirement reserved bytes"))?,
            );
            let end = first_block
                .checked_add(count)
                .ok_or_else(|| violation(mode, "retirement range"))?;
            if generation == 0
                || generation > page_generation
                || count == 0
                || reserved != 0
                || !is_nonreserved_block(first_block, blocks)
                || end > blocks - RESERVED_BLOCKS
            {
                return Err(violation(mode, "invalid retirement range"));
            }
        }
        2 => {
            if key.len() != 9 || value.len() != 32 {
                return Err(violation(mode, "invalid detached-tree job"));
            }
            let job_id = u64::from_be_bytes(
                key[1..9]
                    .try_into()
                    .map_err(|_| violation(mode, "cleanup job ID"))?,
            );
            validate_owner_id(job_id, mode)?;
            let owner = u64::from_le_bytes(
                value[0..8]
                    .try_into()
                    .map_err(|_| violation(mode, "detached-tree owner"))?,
            );
            validate_owner_id(owner, mode)?;
            let low = value[8];
            let high = value[9];
            if !(1..=4).contains(&low)
                || !(1..=4).contains(&high)
                || low > high
                || !all_zero(&value[10..16])
            {
                return Err(violation(mode, "invalid detached-tree kind range"));
            }
            let reference = read_ref(value, 16, "detached-tree reference")?;
            validate_tree_ref(reference, blocks, mode)?;
            if reference.generation > page_generation {
                return Err(violation(mode, "detached-tree reference is newer"));
            }
        }
        3 => {
            if key.len() != 9 || !value.is_empty() {
                return Err(violation(mode, "invalid orphan marker"));
            }
            let object_id = u64::from_be_bytes(
                key[1..9]
                    .try_into()
                    .map_err(|_| violation(mode, "orphan object ID"))?,
            );
            validate_owner_id(object_id, mode)?;
        }
        _ => return Err(violation(mode, "unknown cleanup record kind")),
    }
    Ok(())
}

/// The data blocks one leaf record accounts for, after the checks
/// `encode_records` makes of each record in a leaf.
pub fn leaf_record_blocks(
    kind: TreeKind,
    key: &[u8],
    value: &[u8],
    blocks: u64,
    generation: u64,
) -> Result<u64> {
    if !(1..=1024).contains(&key.len()) {
        return Err(Error::InvalidInput("invalid record key length"));
    }
    if 4 + key.len() + value.len() > MAX_RECORD_BYTES {
        return Err(Error::InvalidInput("record is too large"));
    }
    validate_leaf_record(kind, key, value, blocks, generation, Validation::Input)
}

fn validate_leaf_record(
    kind: TreeKind,
    key: &[u8],
    value: &[u8],
    blocks: u64,
    page_generation: u64,
    mode: Validation,
) -> Result<u64> {
    match kind {
        TreeKind::Catalog => {
            let record_kind = validate_catalog_key(key, mode)?;
            match record_kind {
                1 => validate_inode(value, blocks, mode)?,
                2 => validate_directory_entry(value, mode)?,
                3 => return validate_extent(key, value, blocks, mode),
                4 => validate_checksum_group(key, value, mode)?,
                _ => return Err(violation(mode, "unknown catalog record kind")),
            }
            Ok(0)
        }
        TreeKind::Allocation => {
            validate_allocation_group(key, value, blocks, mode)?;
            Ok(0)
        }
        TreeKind::Cleanup => {
            validate_cleanup_key_value(key, value, blocks, page_generation, mode)?;
            Ok(0)
        }
        TreeKind::Workspace => {
            validate_workspace_run(key, value, blocks, mode)?;
            Ok(0)
        }
    }
}

fn validate_internal_record(
    kind: TreeKind,
    key: &[u8],
    value: &[u8],
    blocks: u64,
    page_generation: u64,
    mode: Validation,
) -> Result<TreeRef> {
    match kind {
        TreeKind::Catalog => {
            validate_catalog_key(key, mode)?;
        }
        TreeKind::Allocation => {
            if key.len() != 8 {
                return Err(violation(mode, "invalid allocation internal key"));
            }
            let group = u64::from_be_bytes(
                key.try_into()
                    .map_err(|_| violation(mode, "allocation internal key"))?,
            );
            if group
                >= allocation_group_count(blocks)
                    .map_err(|_| violation(mode, "allocation internal key"))?
            {
                return Err(violation(mode, "allocation internal key range"));
            }
        }
        TreeKind::Workspace => validate_workspace_key(key, blocks, mode)?,
        TreeKind::Cleanup => {
            if key.len() != 9 && key.len() != 17 {
                return Err(violation(mode, "invalid cleanup internal key"));
            }
            match key[0] {
                1 if key.len() == 17 => {
                    let generation = u64::from_be_bytes(
                        key[1..9]
                            .try_into()
                            .map_err(|_| violation(mode, "cleanup internal key"))?,
                    );
                    if generation == 0 || generation > page_generation {
                        return Err(violation(mode, "invalid retirement generation"));
                    }
                    let first_block = u64::from_be_bytes(
                        key[9..17]
                            .try_into()
                            .map_err(|_| violation(mode, "cleanup internal key"))?,
                    );
                    if !is_nonreserved_block(first_block, blocks) {
                        return Err(violation(mode, "invalid retirement block"));
                    }
                }
                2 | 3 if key.len() == 9 => {
                    validate_owner_id(
                        u64::from_be_bytes(
                            key[1..9]
                                .try_into()
                                .map_err(|_| violation(mode, "cleanup internal key"))?,
                        ),
                        mode,
                    )?;
                }
                _ => return Err(violation(mode, "invalid cleanup internal key")),
            }
        }
    }
    if value.len() != 16 {
        return Err(violation(mode, "internal value is not a tree reference"));
    }
    let reference = TreeRef {
        block: u64::from_le_bytes([
            value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
        ]),
        generation: u64::from_le_bytes([
            value[8], value[9], value[10], value[11], value[12], value[13], value[14], value[15],
        ]),
    };
    validate_page_ref_unchecked_blocks(reference, kind, blocks, mode)?;
    if reference.generation > page_generation {
        return Err(violation(mode, "child generation is newer than parent"));
    }
    Ok(reference)
}

/// Bits in the filter `validate_records` keeps of an internal page's child
/// blocks: ten times the children a page holds, in 256 bytes of stack.
const CHILD_BLOCK_BITS: usize = 2048;

fn validate_records(
    bytes: &[u8],
    payload_bytes: usize,
    count: usize,
    context: RecordValidation,
) -> Result<u64> {
    let RecordValidation {
        kind,
        page_kind,
        page_generation,
        blocks,
        mode,
    } = context;
    let payload_start = PAGE_PAYLOAD_OFFSET;
    if count > payload_bytes / 4 {
        return Err(violation(mode, "record count exceeds payload"));
    }
    let payload_end = payload_start
        .checked_add(payload_bytes)
        .ok_or_else(|| violation(mode, "payload range"))?;
    if payload_end > bytes.len() {
        return Err(violation(mode, "payload range"));
    }
    let payload = &bytes[payload_start..payload_end];
    if page_kind == 1 {
        validate_leaf_records(payload, count, kind, page_generation, blocks, mode)
    } else {
        validate_internal_records(payload, count, kind, page_generation, blocks, mode)?;
        Ok(0)
    }
}

fn validate_leaf_records(
    payload: &[u8],
    count: usize,
    kind: TreeKind,
    page_generation: u64,
    blocks: u64,
    mode: Validation,
) -> Result<u64> {
    let payload_bytes = payload.len();
    let mut position = 0usize;
    let mut data_blocks = 0u64;
    let mut previous: Option<&[u8]> = None;

    for _ in 0..count {
        if position + 4 > payload_bytes {
            return Err(violation(mode, "record exceeds payload"));
        }
        let hdr = u32::from_le_bytes([
            payload[position],
            payload[position + 1],
            payload[position + 2],
            payload[position + 3],
        ]);
        let key_bytes = (hdr & 0xFFFF) as usize;
        let value_bytes = (hdr >> 16) as usize;
        if !(1..=1024).contains(&key_bytes) {
            return Err(violation(mode, "invalid record key length"));
        }
        let record_bytes = 4 + key_bytes + value_bytes;
        if record_bytes > MAX_RECORD_BYTES {
            return Err(violation(mode, "record is too large"));
        }
        let record_end = position + record_bytes;
        if record_end > payload_bytes {
            return Err(violation(mode, "record exceeds payload"));
        }
        let key_start = position + 4;
        let value_start = key_start + key_bytes;
        let key = &payload[key_start..value_start];
        let value = &payload[value_start..record_end];
        if previous.is_some_and(|last_key| key_ge(last_key, key)) {
            return Err(violation(mode, "record keys are not increasing"));
        }
        data_blocks = data_blocks
            .checked_add(validate_leaf_record(
                kind,
                key,
                value,
                blocks,
                page_generation,
                mode,
            )?)
            .ok_or_else(|| violation(mode, "leaf data-block total overflow"))?;
        previous = Some(key);
        position = record_end;
    }

    if position != payload_bytes {
        return Err(violation(mode, "payload has unconsumed bytes"));
    }
    Ok(data_blocks)
}

fn validate_internal_records(
    payload: &[u8],
    count: usize,
    kind: TreeKind,
    page_generation: u64,
    blocks: u64,
    mode: Validation,
) -> Result<()> {
    let payload_bytes = payload.len();
    let mut position = 0usize;
    let mut previous: Option<&[u8]> = None;
    // Which low bits the earlier children's blocks have.
    let mut seen = [0u64; CHILD_BLOCK_BITS / 64];

    for _ in 0..count {
        if position + 4 > payload_bytes {
            return Err(violation(mode, "record exceeds payload"));
        }
        let hdr = u32::from_le_bytes([
            payload[position],
            payload[position + 1],
            payload[position + 2],
            payload[position + 3],
        ]);
        let key_bytes = (hdr & 0xFFFF) as usize;
        let value_bytes = (hdr >> 16) as usize;
        if !(1..=1024).contains(&key_bytes) {
            return Err(violation(mode, "invalid record key length"));
        }
        let record_bytes = 4 + key_bytes + value_bytes;
        if record_bytes > MAX_RECORD_BYTES {
            return Err(violation(mode, "record is too large"));
        }
        let record_end = position + record_bytes;
        if record_end > payload_bytes {
            return Err(violation(mode, "record exceeds payload"));
        }
        let key_start = position + 4;
        let value_start = key_start + key_bytes;
        let key = &payload[key_start..value_start];
        let value = &payload[value_start..record_end];
        if previous.is_some_and(|last_key| key_ge(last_key, key)) {
            return Err(violation(mode, "record keys are not increasing"));
        }
        let reference = validate_internal_record(kind, key, value, blocks, page_generation, mode)?;
        // A child shares a block only with an earlier one whose block
        // has the same low bits, so the rescan of the earlier children
        // runs for those alone.
        let bit = (reference.block as usize) & (CHILD_BLOCK_BITS - 1);
        let mask = 1u64 << (bit & 63);
        if seen[bit >> 6] & mask != 0 {
            let earlier = Records {
                payload: &payload[..position],
                remaining: usize::MAX,
            };
            if earlier
                .filter_map(|(_, value)| value.get(..8))
                .any(|block| *block == reference.block.to_le_bytes())
            {
                return Err(violation(mode, "internal children share a block"));
            }
        }
        seen[bit >> 6] |= mask;
        previous = Some(key);
        position = record_end;
    }

    if position != payload_bytes {
        return Err(violation(mode, "payload has unconsumed bytes"));
    }
    Ok(())
}

fn validate_page_header(
    bytes: &[u8],
    expected: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    parent_generation: u64,
    expected_level: Option<u8>,
    blocks: u64,
) -> Result<(u8, u8, u64, u64, usize, usize)> {
    let page: &[u8; BLOCK_BYTES] = bytes
        .try_into()
        .map_err(|_| Error::Corrupt("page length"))?;
    validate_blocks(blocks, Validation::Input)?;
    validate_page_ref_unchecked_blocks(expected, kind, blocks, Validation::Input)?;
    validate_uuid(uuid, Validation::Input)?;
    if parent_generation == 0 || expected.generation > parent_generation {
        return Err(Error::InvalidInput("invalid parent generation"));
    }
    if expected_level.is_some_and(|level| level > 7) {
        return Err(Error::InvalidInput("invalid expected page level"));
    }

    let stored_crc = u32::from_le_bytes([page[64], page[65], page[66], page[67]]);
    if crc32c_with_zero(page, 64, 68) != stored_crc {
        return Err(Error::Corrupt("page checksum"));
    }
    if page[0..8] != *PAGE_MAGIC {
        return Err(Error::Corrupt("page magic"));
    }
    let revision = u16::from_le_bytes([page[8], page[9]]);
    if !matches!(revision, REVISION | LEGACY_REVISION) {
        return Err(Error::UnsupportedFormat);
    }
    if (page[10] | page[11]) != 0 {
        return Err(Error::UnsupportedFormat);
    }
    let page_kind = page[12];
    if page_kind != 1 && page_kind != 2 {
        return Err(Error::Corrupt("page kind"));
    }
    let tree_kind = match page[13] {
        1 => TreeKind::Catalog,
        2 => TreeKind::Allocation,
        3 => TreeKind::Cleanup,
        4 => TreeKind::Workspace,
        _ => return Err(Error::Corrupt("page tree kind")),
    };
    if tree_kind != kind {
        return Err(Error::Corrupt("page tree kind mismatch"));
    }
    let level = page[14];
    if (page_kind == 1 && level != 0) || (page_kind == 2 && !(1..=7).contains(&level)) {
        return Err(Error::Corrupt("page level"));
    }
    if expected_level.is_some_and(|expected_level| expected_level != level) {
        return Err(Error::Corrupt("unexpected page level"));
    }
    let header_res = u64::from(page[15])
        | u64::from(u32::from_ne_bytes([page[36], page[37], page[38], page[39]]))
        | u64::from(u32::from_ne_bytes([page[68], page[69], page[70], page[71]]))
        | u64::from_ne_bytes([
            page[72], page[73], page[74], page[75], page[76], page[77], page[78], page[79],
        ]);
    if header_res != 0 {
        return Err(Error::Corrupt("page reserved bytes"));
    }
    let self_block = u64::from_le_bytes([
        page[16], page[17], page[18], page[19], page[20], page[21], page[22], page[23],
    ]);
    let page_generation = u64::from_le_bytes([
        page[24], page[25], page[26], page[27], page[28], page[29], page[30], page[31],
    ]);
    if self_block != expected.block
        || page_generation != expected.generation
        || page_generation > parent_generation
    {
        return Err(Error::Corrupt("page identity or generation"));
    }
    if page[40..56] != *uuid {
        return Err(Error::Corrupt("page UUID"));
    }
    let count = usize::from(u16::from_le_bytes([page[32], page[33]]));
    let payload_bytes = usize::from(u16::from_le_bytes([page[34], page[35]]));
    if payload_bytes > PAGE_PAYLOAD_BYTES {
        return Err(Error::Corrupt("page payload length"));
    }
    let data_blocks = u64::from_le_bytes([
        page[56], page[57], page[58], page[59], page[60], page[61], page[62], page[63],
    ]);
    if data_blocks > blocks {
        return Err(Error::Corrupt("page data-block total"));
    }
    if tree_kind != TreeKind::Catalog && data_blocks != 0 {
        return Err(Error::Corrupt("non-catalog data-block total"));
    }
    Ok((
        page_kind,
        level,
        page_generation,
        data_blocks,
        count,
        payload_bytes,
    ))
}

/// Validate the page `expected` refers to and return a view of its records.
#[allow(clippy::too_many_arguments)]
pub fn decode_page<'a>(
    bytes: &'a [u8],
    expected: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    parent_generation: u64,
    expected_level: Option<u8>,
    blocks: u64,
) -> Result<PageView<'a>> {
    let (page_kind, level, page_generation, data_blocks, count, payload_bytes) =
        validate_page_header(
            bytes,
            expected,
            uuid,
            kind,
            parent_generation,
            expected_level,
            blocks,
        )?;
    let leaf_data_blocks = validate_records(
        bytes,
        payload_bytes,
        count,
        RecordValidation {
            kind,
            page_kind,
            page_generation,
            blocks,
            mode: Validation::Disk,
        },
    )?;
    if page_kind == 1 && data_blocks != leaf_data_blocks {
        return Err(Error::Corrupt("leaf data-block total"));
    }
    let payload_end = PAGE_PAYLOAD_OFFSET + payload_bytes;
    if !all_zero(&bytes[payload_end..]) {
        return Err(Error::Corrupt("page padding"));
    }
    if page_kind == 2 && count < 2 {
        return Err(Error::Corrupt("internal page has too few children"));
    }
    Ok(PageView {
        level,
        data_blocks,
        count,
        payload: &bytes[PAGE_PAYLOAD_OFFSET..payload_end],
    })
}

/// The view `decode_page` returned for this page earlier, rechecking only
/// its identity: the caller caches which pages passed `decode_page`.
pub fn verified_page_view<'a>(
    bytes: &'a [u8],
    expected: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    parent_generation: u64,
    expected_level: Option<u8>,
) -> Result<PageView<'a>> {
    let level = *bytes.get(14).ok_or(Error::Corrupt("page length"))?;
    let generation = read_u64_le(bytes, 24, "page generation")?;
    if read_u64_le(bytes, 16, "page self block")? != expected.block
        || generation != expected.generation
        || generation > parent_generation
        || bytes.get(13) != Some(&tree_kind_value(kind))
        || expected_level.is_some_and(|expected| expected != level)
        || bytes.get(40..56) != Some(&uuid[..])
    {
        return Err(Error::Corrupt("page identity or generation"));
    }
    let count = usize::from(read_u16_le(bytes, 32, "page entry count")?);
    let payload_bytes = usize::from(read_u16_le(bytes, 34, "page payload bytes")?);
    let payload = bytes
        .get(PAGE_PAYLOAD_OFFSET..PAGE_PAYLOAD_OFFSET + payload_bytes)
        .ok_or(Error::Corrupt("page payload length"))?;
    Ok(PageView {
        level,
        data_blocks: read_u64_le(bytes, 56, "page data-block total")?,
        count,
        payload,
    })
}

/// A view of a page this writer is still building: only its level, record
/// count, and payload length are read, and nothing is checked beyond bounds.
pub fn draft_page_view(bytes: &[u8]) -> Result<PageView<'_>> {
    let count = usize::from(read_u16_le(bytes, 32, "draft entry count")?);
    let payload_bytes = usize::from(read_u16_le(bytes, 34, "draft payload bytes")?);
    Ok(PageView {
        level: *bytes.get(14).ok_or(Error::Corrupt("draft length"))?,
        data_blocks: 0,
        count,
        payload: bytes
            .get(PAGE_PAYLOAD_OFFSET..PAGE_PAYLOAD_OFFSET + payload_bytes)
            .ok_or(Error::Corrupt("draft payload length"))?,
    })
}

/// Fill a sealed page's header and checksum: its identity, kind, level,
/// subtree total, and UUID. Records must already be in place.
pub fn seal_page(
    page: &mut [u8; BLOCK_BYTES],
    reference: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    data_blocks: u64,
) {
    page[0..8].copy_from_slice(PAGE_MAGIC);
    put_u16_le(page, 8, REVISION);
    put_u16_le(page, 10, 0);
    page[12] = if page[14] == 0 { 1 } else { 2 };
    page[13] = tree_kind_value(kind);
    page[15] = 0;
    put_u64_le(page, 16, reference.block);
    put_u64_le(page, 24, reference.generation);
    page[36..40].fill(0);
    page[40..56].copy_from_slice(uuid);
    put_u64_le(page, 56, data_blocks);
    page[68..80].fill(0);
    put_u32_le(page, 64, 0);
    let crc = crc32c(page);
    put_u32_le(page, 64, crc);
}

/// Bytes of payload a page can hold.
pub const PAGE_CAPACITY: usize = PAGE_PAYLOAD_BYTES;
/// Offset of the payload in a page.
pub const PAYLOAD_OFFSET: usize = PAGE_PAYLOAD_OFFSET;

/// The selected current root from the decoded A and B roots (FORMAT.md
/// section 3, "Selection and reopen"): the highest valid generation, where
/// valid roots must agree on identity and equal generations on content.
pub fn select_root<'a>(a: Option<&'a Root>, b: Option<&'a Root>) -> Result<&'a Root> {
    match (a, b) {
        (None, None) => Err(Error::Corrupt("neither current root is valid")),
        (Some(root), None) | (None, Some(root)) => Ok(root),
        (Some(a), Some(b)) => {
            if a.uuid != b.uuid {
                return Err(Error::Corrupt("root UUIDs conflict"));
            }
            if a.generation == b.generation && a != b {
                return Err(Error::Corrupt("same-generation roots conflict"));
            }
            Ok(if a.generation >= b.generation { a } else { b })
        }
    }
}

/// A decoded root, `None` for a checksum-invalid or corrupt one, or the
/// error that must fail the open, such as an unsupported format.
pub fn supported_root(root: Result<Root>) -> Result<Option<Root>> {
    match root {
        Ok(root) => Ok(Some(root)),
        Err(Error::Corrupt(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Validate `records` for one page and return the payload length and the
/// leaf data-block total, writing them into `page` when there is one.
fn encode_records(
    mut page: Option<&mut [u8; BLOCK_BYTES]>,
    records: &[(&[u8], &[u8])],
    kind: TreeKind,
    reference: TreeRef,
    blocks: u64,
    level: u8,
) -> Result<(usize, u64)> {
    if records.len() > usize::from(u16::MAX) {
        return Err(Error::InvalidInput("too many page records"));
    }
    let mut position = PAGE_PAYLOAD_OFFSET;
    let mut data_blocks = 0u64;
    let mut previous_key: Option<&[u8]> = None;
    for (key, value) in records {
        if !(1..=1024).contains(&key.len()) {
            return Err(Error::InvalidInput("invalid record key length"));
        }
        if previous_key.is_some_and(|previous| key_ge(previous, key)) {
            return Err(Error::InvalidInput("record keys are not increasing"));
        }
        let record_bytes = 4usize
            .checked_add(key.len())
            .and_then(|total| total.checked_add(value.len()))
            .ok_or(Error::InvalidInput("record length overflow"))?;
        if record_bytes > MAX_RECORD_BYTES {
            return Err(Error::InvalidInput("record is too large"));
        }
        let end = position
            .checked_add(record_bytes)
            .ok_or(Error::InvalidInput("page payload overflow"))?;
        if end > BLOCK_BYTES {
            return Err(Error::InvalidInput("page payload is too large"));
        }
        let key_len = u16::try_from(key.len()).map_err(|_| Error::InvalidInput("key length"))?;
        let value_len =
            u16::try_from(value.len()).map_err(|_| Error::InvalidInput("value length"))?;
        if let Some(page) = page.as_deref_mut() {
            put_u16_le(page, position, key_len);
            put_u16_le(page, position + 2, value_len);
            page[position + 4..position + 4 + key.len()].copy_from_slice(key);
            let value_start = position + 4 + key.len();
            page[value_start..end].copy_from_slice(value);
        }

        let record_blocks = if level == 0 {
            validate_leaf_record(
                kind,
                key,
                value,
                blocks,
                reference.generation,
                Validation::Input,
            )?
        } else {
            validate_internal_record(
                kind,
                key,
                value,
                blocks,
                reference.generation,
                Validation::Input,
            )?;
            0
        };
        data_blocks = data_blocks
            .checked_add(record_blocks)
            .ok_or(Error::InvalidInput("leaf data-block total overflow"))?;
        if data_blocks > blocks {
            return Err(Error::InvalidInput(
                "leaf data-block total exceeds geometry",
            ));
        }
        previous_key = Some(key);
        position = end;
    }
    Ok((position - PAGE_PAYLOAD_OFFSET, data_blocks))
}

/// Encode a leaf holding `records` into `page`.
pub fn encode_leaf(
    page: &mut [u8; BLOCK_BYTES],
    reference: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    records: &[(&[u8], &[u8])],
    blocks: u64,
) -> Result<()> {
    encode_node(page, reference, uuid, kind, records, blocks, 0, 0)
}

/// The data-block total of a leaf holding `records`, after every check
/// `encode_leaf` makes, without building the page.
pub fn leaf_data_blocks(
    reference: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    records: &[(&[u8], &[u8])],
    blocks: u64,
) -> Result<u64> {
    validate_node(reference, uuid, kind, records, blocks, 0, 0)?;
    let (payload_bytes, data_blocks) = encode_records(None, records, kind, reference, blocks, 0)?;
    u16::try_from(payload_bytes).map_err(|_| Error::InvalidInput("payload length"))?;
    Ok(data_blocks)
}

fn validate_node(
    reference: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    records: &[(&[u8], &[u8])],
    blocks: u64,
    level: u8,
    child_data_blocks: u64,
) -> Result<()> {
    validate_blocks(blocks, Validation::Input)?;
    validate_page_ref(reference, kind, blocks, Validation::Input)?;
    validate_uuid(uuid, Validation::Input)?;
    if level > 7
        || (level > 0 && records.len() < 2)
        || child_data_blocks > blocks
        || (kind != TreeKind::Catalog && child_data_blocks != 0)
    {
        return Err(Error::InvalidInput(
            "invalid internal page level or aggregate",
        ));
    }
    Ok(())
}

/// Encode a page of `level` holding `records` into `page`.
#[allow(clippy::too_many_arguments)]
pub fn encode_node(
    page: &mut [u8; BLOCK_BYTES],
    reference: TreeRef,
    uuid: &[u8; 16],
    kind: TreeKind,
    records: &[(&[u8], &[u8])],
    blocks: u64,
    level: u8,
    child_data_blocks: u64,
) -> Result<()> {
    validate_node(
        reference,
        uuid,
        kind,
        records,
        blocks,
        level,
        child_data_blocks,
    )?;
    page[0..8].copy_from_slice(PAGE_MAGIC);
    put_u16_le(page, 8, REVISION);
    put_u16_le(page, 10, 0);
    page[12] = if level == 0 { 1 } else { 2 };
    page[13] = tree_kind_value(kind);
    page[14] = level;
    page[15] = 0;
    put_u64_le(page, 16, reference.block);
    put_u64_le(page, 24, reference.generation);
    page[36..40].fill(0);
    page[64..80].fill(0);
    let (payload_bytes, leaf_data_blocks) =
        encode_records(Some(&mut *page), records, kind, reference, blocks, level)?;
    page[PAGE_PAYLOAD_OFFSET + payload_bytes..].fill(0);
    let data_blocks = if level == 0 {
        leaf_data_blocks
    } else {
        child_data_blocks
    };
    let count = u16::try_from(records.len()).map_err(|_| Error::InvalidInput("record count"))?;
    let payload =
        u16::try_from(payload_bytes).map_err(|_| Error::InvalidInput("payload length"))?;
    put_u16_le(page, 32, count);
    put_u16_le(page, 34, payload);
    page[40..56].copy_from_slice(uuid);
    put_u64_le(page, 56, data_blocks);
    let crc = crc32c(page);
    put_u32_le(page, 64, crc);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page whose children share a block is refused wherever the two
    /// stand, and children whose blocks share only their low bits are not.
    #[test]
    fn internal_children_on_one_block_are_refused() {
        const CHILDREN: usize = 5;
        let reference = TreeRef {
            block: 1024,
            generation: 2,
        };
        let uuid = [7; 16];
        let blocks = 1 << 18;
        let decode = |child_blocks: [u64; CHILDREN]| {
            let keys: [[u8; 9]; CHILDREN] =
                core::array::from_fn(|index| [3, 0, 0, 0, 0, 0, 0, 0, index as u8 + 1]);
            let values: [[u8; 16]; CHILDREN] = core::array::from_fn(|index| {
                let mut value = [0; 16];
                value[..8].copy_from_slice(&(3000 + index as u64).to_le_bytes());
                value[8..].copy_from_slice(&1u64.to_le_bytes());
                value
            });
            let records: [(&[u8], &[u8]); CHILDREN] =
                core::array::from_fn(|index| (&keys[index][..], &values[index][..]));
            let mut page = [0; BLOCK_BYTES];
            encode_node(
                &mut page,
                reference,
                &uuid,
                TreeKind::Cleanup,
                &records,
                blocks,
                1,
                0,
            )
            .unwrap();
            // Point the children at `child_blocks` and reseal the page.
            for (index, block) in child_blocks.iter().enumerate() {
                let at = PAGE_PAYLOAD_OFFSET + index * 29 + 13;
                page[at..at + 8].copy_from_slice(&block.to_le_bytes());
            }
            put_u32_le(&mut page, 64, 0);
            let crc = crc32c(&page);
            put_u32_le(&mut page, 64, crc);
            decode_page(&page, reference, &uuid, TreeKind::Cleanup, 2, None, blocks)
                .map(|view| view.len())
        };
        let step = CHILD_BLOCK_BITS as u64;
        let distinct = [2000, 2000 + step, 2000 + 2 * step, 2001, 2001 + step];
        assert_eq!(decode(distinct), Ok(CHILDREN));
        for first in 0..CHILDREN {
            for second in first + 1..CHILDREN {
                let mut shared = distinct;
                shared[second] = shared[first];
                assert_eq!(
                    decode(shared),
                    Err(Error::Corrupt("internal children share a block")),
                    "{first} and {second}"
                );
            }
        }
    }

    /// Binary and linear floor searches agree on every key, present or not.
    #[test]
    fn floor_record_matches_a_linear_search() {
        let keys: [[u8; 8]; 40] =
            core::array::from_fn(|index| ((index as u64 + 1) * 10).to_be_bytes());
        // Records of eight-byte keys and empty values.
        let mut payload = [0u8; 40 * 12];
        for (index, key) in keys.iter().enumerate() {
            payload[index * 12..index * 12 + 2].copy_from_slice(&8u16.to_le_bytes());
            payload[index * 12 + 4..index * 12 + 12].copy_from_slice(key);
        }
        let view = PageView {
            level: 0,
            data_blocks: 0,
            count: 40,
            payload: &payload,
        };
        for probe in 0..420u64 {
            let probe = probe.to_be_bytes();
            let expected = keys.iter().rposition(|key| key <= &probe);
            for scratch in [&mut [0u16; 64][..], &mut [0u16; 8][..]] {
                let found = view.floor_record(&probe, <[u8]>::cmp, scratch);
                assert_eq!(found.as_ref().map(|(index, _)| *index), expected);
                if let Some((index, mut from)) = found {
                    assert_eq!(from.len(), 40 - index);
                    assert_eq!(from.next().map(|(key, _)| key), Some(&keys[index][..]));
                }
            }
        }
    }
}
