//! Bounded COW edits. Draft links have no disk address until allocation converges.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

#[cfg(debug_assertions)]
use crate::format::decode_page;
use crate::format::{
    BLOCK_BYTES, Page, Root, TreeKind, TreeRef, encode_node, leaf_data_blocks, leaf_record_blocks,
};
use crate::{BlockDevice, Error, Result};

const PAYLOAD: usize = BLOCK_BYTES - 80;
pub(crate) const MAX_DRAFTS: usize = 4096;
const MAX_READS: usize = 1_048_576;
const CACHE_PAGES: usize = 4096;
pub(crate) type Record = (Vec<u8>, Vec<u8>);

/// A cached or drafted leaf's records in key order: every key and value in
/// one buffer, with a span per record. Decoding a page into a leaf, copying a
/// leaf to change one record, and dropping it each cost two allocations
/// instead of two per record: with a shared allocation per key and per value,
/// loading, copying and dropping nodes took a third to a half of the core's
/// time in a file creation, a removal and a first listing.
#[derive(Default)]
struct Leaf {
    /// Each record's key followed by its value, in no particular order.
    bytes: Vec<u8>,
    spans: Vec<Span>,
    /// Bytes of removed and replaced records still in `bytes`. A copy drops them.
    dead: usize,
}

/// Where one record lies in `Leaf::bytes`.
#[derive(Clone, Copy)]
struct Span {
    start: u32,
    key: u16,
    value: u16,
}

/// Room a copied leaf keeps for the record its edit adds, so the edit does
/// not grow the buffers the copy just allocated.
const LEAF_SLACK: usize = 256;

impl Clone for Leaf {
    fn clone(&self) -> Self {
        let mut copy = Self {
            bytes: Vec::with_capacity(self.bytes.len() - self.dead + LEAF_SLACK),
            spans: Vec::with_capacity(self.spans.len() + 1),
            dead: 0,
        };
        if self.dead == 0 {
            copy.bytes.extend_from_slice(&self.bytes);
            copy.spans.extend_from_slice(&self.spans);
            return copy;
        }
        for span in &self.spans {
            let start = span.start as usize;
            let end = start + usize::from(span.key) + usize::from(span.value);
            // A copy is no longer than its source, whose offsets fit.
            copy.spans.push(Span {
                start: copy.bytes.len() as u32,
                ..*span
            });
            copy.bytes.extend_from_slice(&self.bytes[start..end]);
        }
        copy
    }
}

/// Fast lexicographic byte comparison using an 8-byte big-endian prefix.
/// Catalog, allocation, and cleanup keys begin with fixed-width 8-byte fields,
/// so comparing the leading `u64` avoids libc `memcmp` calls on almost every
/// binary-search step.
#[inline(always)]
pub(crate) fn fast_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    if a.len() >= 8 && b.len() >= 8 {
        let aw = u64::from_be_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
        let bw = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        if aw != bw {
            return aw.cmp(&bw);
        }
        let a = &a[8..];
        let b = &b[8..];
        if a.len() >= 8 && b.len() >= 8 {
            let aw2 = u64::from_be_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
            let bw2 = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            if aw2 != bw2 {
                return aw2.cmp(&bw2);
            }
            return a[8..].cmp(&b[8..]);
        }
        return a.cmp(b);
    }
    a.cmp(b)
}

impl Leaf {
    fn from_records<'a>(records: impl IntoIterator<Item = (&'a [u8], &'a [u8])>) -> Result<Self> {
        let mut leaf = Self::default();
        for (key, value) in records {
            leaf.push(key, value)?;
        }
        Ok(leaf)
    }

    /// `from_records` for a decoded page, with both buffers allocated once.
    fn from_page(records: &[(&[u8], &[u8])]) -> Result<Self> {
        let bytes = records
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum();
        let mut leaf = Self {
            bytes: Vec::with_capacity(bytes),
            spans: Vec::with_capacity(records.len()),
            dead: 0,
        };
        for (key, value) in records {
            leaf.push(key, value)?;
        }
        Ok(leaf)
    }

    /// Build a `Leaf` directly from an on-disk `PageView` without an
    /// intermediate `Vec<(&[u8], &[u8])>` allocation.
    fn from_view(view: &carryfs_ondisk::format::PageView<'_>) -> Result<Self> {
        let count = view.len();
        let payload = view.payload_len().saturating_sub(4 * count);
        let mut leaf = Self {
            bytes: Vec::with_capacity(payload),
            spans: Vec::with_capacity(count),
            dead: 0,
        };
        for (key, value) in view.records() {
            leaf.push(key, value)?;
        }
        Ok(leaf)
    }

    fn len(&self) -> usize {
        self.spans.len()
    }

    fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline(always)]
    fn key_at(&self, span: Span) -> &[u8] {
        let start = span.start as usize;
        &self.bytes[start..start + usize::from(span.key)]
    }

    #[inline(always)]
    fn key(&self, index: usize) -> &[u8] {
        self.key_at(self.spans[index])
    }

    fn record(&self, index: usize) -> (&[u8], &[u8]) {
        self.at(self.spans[index])
    }

    #[inline(always)]
    fn at(&self, span: Span) -> (&[u8], &[u8]) {
        let start = span.start as usize;
        let value = start + usize::from(span.key);
        (
            &self.bytes[start..value],
            &self.bytes[value..value + usize::from(span.value)],
        )
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = (&[u8], &[u8])> {
        self.spans.iter().map(|span| self.at(*span))
    }

    fn slices(&self) -> Vec<(&[u8], &[u8])> {
        self.iter().collect()
    }

    #[inline]
    fn search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        self.spans
            .binary_search_by(|span| fast_cmp(self.key_at(*span), key))
    }

    /// The number of leading records whose keys satisfy `before`.
    #[inline]
    fn partition_point(&self, before: impl Fn(&[u8]) -> bool) -> usize {
        self.spans
            .partition_point(|span| before(self.key_at(*span)))
    }

    /// The bytes record `index` takes in a page.
    fn record_bytes(&self, index: usize) -> usize {
        let span = self.spans[index];
        4 + usize::from(span.key) + usize::from(span.value)
    }

    /// The bytes these records take in a page: `bytes` holds every live
    /// record's key and value once, and the `dead` ones besides.
    fn payload(&self) -> usize {
        4 * self.spans.len() + self.bytes.len() - self.dead
    }

    /// The first key as an edge's minimum, sharing `old` when it is unchanged.
    fn minimum(&self, old: Option<&Key>) -> Key {
        match (self.spans.first(), old) {
            (None, _) => Key::from(&[][..]),
            (Some(first), Some(old)) if self.at(*first).0 == old.as_ref() => old.clone(),
            (Some(first), _) => Key::from(self.at(*first).0),
        }
    }

    fn store(&mut self, key: &[u8], value: &[u8]) -> Result<Span> {
        let span = Span {
            start: u32::try_from(self.bytes.len()).map_err(|_| Error::LimitExceeded)?,
            key: u16::try_from(key.len()).map_err(|_| Error::InvalidInput("oversized record"))?,
            value: u16::try_from(value.len())
                .map_err(|_| Error::InvalidInput("oversized record"))?,
        };
        self.bytes.extend_from_slice(key);
        self.bytes.extend_from_slice(value);
        Ok(span)
    }

    fn push(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let span = self.store(key, value)?;
        self.spans.push(span);
        Ok(())
    }

    fn insert(&mut self, index: usize, key: &[u8], value: &[u8]) -> Result<()> {
        let span = self.store(key, value)?;
        self.spans.insert(index, span);
        Ok(())
    }

    fn replace_value(&mut self, index: usize, value: &[u8]) -> Result<()> {
        let old = self.spans[index];
        let start = old.start as usize;
        if value.len() == usize::from(old.value) {
            let at = start + usize::from(old.key);
            self.bytes[at..at + value.len()].copy_from_slice(value);
            return Ok(());
        }
        let new_start = u32::try_from(self.bytes.len()).map_err(|_| Error::LimitExceeded)?;
        let new_value =
            u16::try_from(value.len()).map_err(|_| Error::InvalidInput("oversized record"))?;
        self.bytes
            .extend_from_within(start..start + usize::from(old.key));
        self.bytes.extend_from_slice(value);
        self.spans[index] = Span {
            start: new_start,
            key: old.key,
            value: new_value,
        };
        self.dead += usize::from(old.key) + usize::from(old.value);
        Ok(())
    }

    /// Replace record `index`'s value, optionally saving the previous value
    /// when overwritten in place so `Forest::rewind` can restore it.
    fn replace_value_undoable(
        &mut self,
        index: usize,
        value: &[u8],
        save: bool,
    ) -> Result<(Span, SavedValue, usize, usize)> {
        let old = self.spans[index];
        let old_bytes_len = self.bytes.len();
        let old_dead = self.dead;
        let start = old.start as usize;
        if value.len() == usize::from(old.value) {
            let at = start + usize::from(old.key);
            let saved = if save {
                SavedValue::from_slice(&self.bytes[at..at + value.len()])
            } else {
                SavedValue::Appended
            };
            self.bytes[at..at + value.len()].copy_from_slice(value);
            return Ok((old, saved, old_bytes_len, old_dead));
        }
        let new_start = u32::try_from(self.bytes.len()).map_err(|_| Error::LimitExceeded)?;
        let new_value =
            u16::try_from(value.len()).map_err(|_| Error::InvalidInput("oversized record"))?;
        self.bytes
            .extend_from_within(start..start + usize::from(old.key));
        self.bytes.extend_from_slice(value);
        self.spans[index] = Span {
            start: new_start,
            key: old.key,
            value: new_value,
        };
        self.dead += usize::from(old.key) + usize::from(old.value);
        Ok((old, SavedValue::Appended, old_bytes_len, old_dead))
    }

    fn remove(&mut self, index: usize) {
        self.remove_range(index..index + 1);
    }

    fn remove_range(&mut self, range: std::ops::Range<usize>) {
        self.dead += self
            .spans
            .drain(range)
            .map(|span| usize::from(span.key) + usize::from(span.value))
            .sum::<usize>();
    }

    /// Move the records from `at` on into a new leaf.
    fn split_off(&mut self, at: usize) -> Result<Self> {
        let right = Self::from_records(self.spans[at..].iter().map(|span| self.at(*span)))?;
        self.remove_range(at..self.spans.len());
        Ok(right)
    }

    fn append(&mut self, other: &Self) -> Result<()> {
        for (key, value) in other.iter() {
            self.push(key, value)?;
        }
        Ok(())
    }
}

/// Metadata a volume already read and verified, or built and published itself:
/// decoded tree nodes, with a branch's child edges already checked, and the
/// decoded workspace bank. A copy-on-write page never changes under its
/// (block, generation) reference, so entries stay valid across publications.
/// A built page enters only once its publication has committed, because an
/// unpublished plan's generation is reused by the next one, which may assign
/// the same block to another page.
/// Damage behind a cached page goes unnoticed until the entry is dropped.
/// Writable volumes and scrub retain nodes between calls. Other read-only
/// operations cache only until their current catalog read ends.
#[derive(Default)]
pub(crate) struct Cache {
    nodes: HashMap<(u64, u64, TreeKind), Node, BuildHasherDefault<PageHasher>>,
    pub workspace: Option<(TreeRef, Vec<u64>)>,
    /// The leaf the last point lookup ended in, and the root it descended from.
    finger: Option<Finger>,
}

/// Where the last lookup in a published tree ended. A listing asks for the
/// attributes of one object after another, and objects created together sit
/// in the same catalog leaf, so the next key usually lies between this leaf's
/// first and last keys and needs no descent from the root: the descents were
/// about a third of the core's time in a listing that reads no page.
#[derive(Clone, Copy)]
struct Finger {
    root: TreeRef,
    kind: TreeKind,
    leaf: TreeRef,
}

/// Hashes page references for `Cache` and for the checker's lookup memo:
/// every tree level of every read looks one up, and an ordered map spent ten
/// comparisons per level on it. Block numbers come from disk, so a crafted
/// image could make them collide; that can only slow the bounded maps, never
/// make them wrong.
#[derive(Default)]
pub(crate) struct PageHasher(u64);

impl Hasher for PageHasher {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }

    fn write_isize(&mut self, value: isize) {
        self.write_u64(value as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// A leaf read from its page and verified as `Forest::disk_page` verifies it.
pub(crate) struct CheckedLeaf {
    reference: TreeRef,
    kind: TreeKind,
    records: Leaf,
    data_blocks: u64,
}

/// A walk over one published tree's leaves in key order, apart from any
/// forest, for a reader that runs ahead of a mounted volume on a device
/// handle of its own. Each page is decoded and verified against its
/// reference; a leaf's place under its parent is checked when a lookup
/// first reaches it, as for any cached node.
pub(crate) struct LeafWalk {
    kind: TreeKind,
    /// Pages still to read, the next one last: reference, the generation of
    /// the page that names it, and the level that page expects.
    pending: Vec<(TreeRef, u64, Option<u8>)>,
    /// Pages left before the walk gives up on a tree it cannot finish.
    budget: usize,
}

impl LeafWalk {
    pub(crate) fn new(root: &Root, kind: TreeKind, reference: TreeRef) -> Self {
        Self {
            kind,
            pending: vec![(reference, root.generation, None)],
            // Every leaf that may be kept, and the branches above them.
            budget: CACHE_PAGES,
        }
    }

    /// Read up to `limit` further leaves. An empty result ends the walk.
    pub(crate) fn next(
        &mut self,
        device: &mut impl BlockDevice,
        root: &Root,
        limit: usize,
    ) -> Result<Vec<CheckedLeaf>> {
        let mut leaves = Vec::new();
        while leaves.len() < limit
            && self.budget > 0
            && let Some((reference, parent_generation, level)) = self.pending.pop()
        {
            self.budget -= 1;
            if reference.block < 512 || reference.block >= root.blocks.saturating_sub(512) {
                return Err(Error::Corrupt("out-of-range tree page"));
            }
            let offset = reference
                .block
                .checked_mul(BLOCK_BYTES as u64)
                .ok_or(Error::Corrupt("tree page offset overflow"))?;
            let mut page = [0u8; BLOCK_BYTES];
            device.read_metadata_exact_at(offset, &mut page)?;
            let decoded = carryfs_ondisk::format::decode_page(
                &page,
                reference,
                &root.uuid,
                self.kind,
                parent_generation,
                level,
                root.blocks,
            )?;
            if decoded.level == 0 {
                leaves.push(CheckedLeaf {
                    reference,
                    kind: self.kind,
                    records: Leaf::from_view(&decoded)?,
                    data_blocks: decoded.data_blocks,
                });
                continue;
            }
            let first = self.pending.len();
            // Hint the children in runs of adjacent blocks, as `load_disk` does.
            let mut run: Option<(u64, usize)> = None;
            for (_, value) in decoded.records() {
                let child = tree_ref(value)?;
                if child.generation > reference.generation {
                    return Err(Error::Corrupt("child generation exceeds parent"));
                }
                let offset = child
                    .block
                    .checked_mul(BLOCK_BYTES as u64)
                    .ok_or(Error::Corrupt("tree page offset overflow"))?;
                match run {
                    Some((start, len))
                        if start.checked_add(len as u64) == Some(offset) && len < 64 * 1024 =>
                    {
                        run = Some((start, len + BLOCK_BYTES));
                    }
                    Some((start, len)) => {
                        device.prefetch_metadata(start, len)?;
                        run = Some((offset, BLOCK_BYTES));
                    }
                    None => run = Some((offset, BLOCK_BYTES)),
                }
                self.pending
                    .push((child, reference.generation, Some(decoded.level - 1)));
            }
            if let Some((start, len)) = run {
                device.prefetch_metadata(start, len)?;
            }
            self.pending[first..].reverse();
        }
        Ok(leaves)
    }
}

/// Pages encoded at their blocks, and the same pages as nodes to cache.
pub(crate) type Encoded = (Vec<(u64, Page)>, Vec<Built>);

/// A page a plan encoded, as `load_disk` would rebuild it from those bytes.
pub(crate) struct Built {
    reference: TreeRef,
    node: Node,
}

impl Cache {
    /// Cache the pages a committed publication wrote, so the next transaction
    /// does not read back, decode, and re-verify pages this volume just built.
    /// Rereading them was about 12 device reads per file creation through the
    /// Linux adapter.
    pub(crate) fn insert_built(&mut self, built: Vec<Built>) {
        for Built { reference, node } in built {
            self.insert(reference, node);
        }
    }

    /// Keep a leaf the writable open's check has just read and verified, while
    /// half the bound is free: the first operations after a mount then use
    /// the pages the check decoded instead of reading and verifying each one
    /// again, which was most of the core's time in a first listing.
    /// Branches are left to their first use, which checks their children.
    pub(crate) fn keep_checked_leaf(
        &mut self,
        reference: TreeRef,
        kind: TreeKind,
        records: &[(&[u8], &[u8])],
        data_blocks: u64,
    ) -> Result<()> {
        let key = (reference.block, reference.generation, kind);
        if self.has_room() && !self.nodes.contains_key(&key) {
            self.keep(CheckedLeaf {
                reference,
                kind,
                records: Leaf::from_page(records)?,
                data_blocks,
            });
        }
        Ok(())
    }

    /// Whether leaves read ahead of use may still enter: they take at most
    /// half the bound, so the first reads that follow do not empty the cache.
    pub(crate) fn has_room(&self) -> bool {
        self.nodes.len() < CACHE_PAGES / 2
    }

    /// Keep a verified leaf unless its page is already cached.
    pub(crate) fn keep(&mut self, leaf: CheckedLeaf) {
        let edge = Edge {
            link: Link::Disk(leaf.reference),
            minimum: leaf.records.minimum(None),
            level: 0,
            data_blocks: leaf.data_blocks,
        };
        self.nodes
            .entry((leaf.reference.block, leaf.reference.generation, leaf.kind))
            .or_insert(Node {
                kind: leaf.kind,
                entries: Entries::Leaf(leaf.records),
                edge,
            });
    }

    fn insert(&mut self, reference: TreeRef, node: Node) {
        // At the bound, drop all leaves and keep branches. Loading a branch reads
        // and verifies every child page, so clearing a branch made the next
        // lookup below it cost about 60 page loads: a 5,139-file catalog
        // overflowed the bound every few lookups and each `attributes` call
        // reloaded the root. Branches are a small fraction of a tree; if they
        // alone fill half the bound, clear everything.
        if self.nodes.len() >= CACHE_PAGES {
            self.nodes
                .retain(|_, node| matches!(node.entries, Entries::Branch(_)));
            if self.nodes.len() >= CACHE_PAGES / 2 {
                self.nodes.clear();
            }
        }
        self.nodes
            .insert((reference.block, reference.generation, node.kind), node);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    Disk(TreeRef),
    Draft(usize),
}

/// An edge's minimum key. Every descent copies the edge it follows, and a
/// branch that takes a base of its own copies all its children's. A key of
/// up to `KEY_INLINE` bytes is stored in place, so those copies are plain
/// memory moves: every fixed-width key fits, and so does a directory entry's
/// with a folded name of up to 21 bytes. A longer key is shared, which costs
/// an atomic reference-count update per copy and per drop instead of an
/// allocation. With every key shared, a file creation takes 4% longer and a
/// removal 7%.
#[derive(Clone, Debug)]
pub(crate) enum Key {
    Inline { len: u8, bytes: [u8; KEY_INLINE] },
    Shared(Arc<[u8]>),
}

/// Makes `Key` 32 bytes. A bound of 62 covers longer names but made file
/// creation 12% slower, because every copied edge grows with it.
const KEY_INLINE: usize = 30;

impl From<&[u8]> for Key {
    fn from(key: &[u8]) -> Self {
        if key.len() > KEY_INLINE {
            return Self::Shared(Arc::from(key));
        }
        let mut bytes = [0; KEY_INLINE];
        bytes[..key.len()].copy_from_slice(key);
        Self::Inline {
            // At most `KEY_INLINE`.
            len: key.len() as u8,
            bytes,
        }
    }
}

impl std::ops::Deref for Key {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Inline { len, bytes } => &bytes[..usize::from(*len)],
            Self::Shared(key) => key,
        }
    }
}

impl AsRef<[u8]> for Key {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        (**self).partial_cmp(&**other)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Edge {
    pub link: Link,
    pub minimum: Key,
    pub level: u8,
    pub data_blocks: u64,
}

/// A branch's children in key order. An edit copies each node on its path to
/// keep the version before it, and a copy of every child was a fifth of a
/// file creation's time. So a copy shares `base` and holds only the children
/// it replaced since, and gets a base of its own once those pass `PATCHES`
/// or the children's number changes.
#[derive(Default)]
struct Branch {
    base: Arc<[Edge]>,
    /// Replaced children by index. They hide `base` at the same index.
    patches: Vec<(usize, Edge)>,
    /// True when no patch has changed a child's `minimum` key relative to
    /// `base`, allowing binary search to read `base` directly without scanning
    /// `patches`.
    minimums_clean: bool,
}

impl Clone for Branch {
    fn clone(&self) -> Self {
        let mut patches = if self.patches.is_empty() {
            Vec::new()
        } else {
            Vec::with_capacity((self.patches.len() + 1).min(PATCHES))
        };
        patches.extend_from_slice(&self.patches);
        Self {
            base: Arc::clone(&self.base),
            patches,
            minimums_clean: self.minimums_clean,
        }
    }
}

/// Replaced children a branch holds before it copies its base.
const PATCHES: usize = 8;

impl From<Vec<Edge>> for Branch {
    fn from(children: Vec<Edge>) -> Self {
        Self {
            base: children.into(),
            patches: Vec::new(),
            minimums_clean: true,
        }
    }
}

impl std::ops::Index<usize> for Branch {
    type Output = Edge;

    fn index(&self, index: usize) -> &Edge {
        self.patches
            .iter()
            .find(|(at, _)| *at == index)
            .map_or(&self.base[index], |(_, child)| child)
    }
}

impl Branch {
    fn len(&self) -> usize {
        self.base.len()
    }

    fn is_empty(&self) -> bool {
        self.base.is_empty()
    }

    fn get(&self, index: usize) -> Option<&Edge> {
        (index < self.len()).then(|| &self[index])
    }

    fn last(&self) -> Option<&Edge> {
        self.get(self.len().checked_sub(1)?)
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = &Edge> + ExactSizeIterator {
        (0..self.len()).map(|index| &self[index])
    }

    /// The number of leading children that satisfy `before`.
    #[inline]
    fn partition_point(&self, before: impl Fn(&Edge) -> bool) -> usize {
        if self.patches.is_empty() {
            return self.base.partition_point(before);
        }
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let middle = low + (high - low) / 2;
            if before(&self[middle]) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// Number of leading children whose `minimum` satisfies `before`.
    /// When no patch has changed a child's `minimum`, searches `base` directly.
    #[inline]
    fn partition_point_minimum(&self, before: impl Fn(&[u8]) -> bool) -> usize {
        if self.minimums_clean || self.patches.is_empty() {
            return self.base.partition_point(|child| before(&child.minimum));
        }
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let middle = low + (high - low) / 2;
            if before(&self[middle].minimum) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    fn into_vec(self) -> Vec<Edge> {
        self.iter().cloned().collect()
    }

    /// Replace the child at `index`, in the base when no other version shares it.
    fn set(&mut self, index: usize, child: Edge, same_minimum: bool) {
        if let Some(base) = Arc::get_mut(&mut self.base) {
            for (at, patch) in self.patches.drain(..) {
                base[at] = patch;
            }
            base[index] = child;
            self.minimums_clean = true;
        } else if let Some((_, patch)) = self.patches.iter_mut().find(|(at, _)| *at == index) {
            if !same_minimum {
                self.minimums_clean = false;
            }
            *patch = child;
        } else if self.patches.len() < PATCHES {
            if !same_minimum {
                self.minimums_clean = false;
            }
            self.patches.push((index, child));
        } else {
            let mut children = std::mem::take(self).into_vec();
            children[index] = child;
            *self = children.into();
        }
    }

    /// Restore a child replaced in-place by `BranchSet` undo.
    fn undo_set(&mut self, index: usize, old_child: Edge, old_minimums_clean: bool) {
        self.set(index, old_child, false);
        self.minimums_clean = old_minimums_clean;
    }

    /// Renumber the children's links. Only a draft's own children link to
    /// drafts, so a base shared with a published node stays as it is.
    fn relink(&mut self, relink: impl Fn(&mut Link)) {
        if self
            .base
            .iter()
            .all(|child| matches!(child.link, Link::Disk(_)))
        {
            for (_, patch) in &mut self.patches {
                relink(&mut patch.link);
            }
            return;
        }
        match Arc::get_mut(&mut self.base) {
            // Apply the patches first: a child one hides may link to a
            // draft that is gone, which has no new number.
            Some(base) => {
                for (at, patch) in self.patches.drain(..) {
                    base[at] = patch;
                }
                for child in base {
                    relink(&mut child.link);
                }
            }
            None => {
                let mut children = std::mem::take(self).into_vec();
                for child in &mut children {
                    relink(&mut child.link);
                }
                *self = children.into();
            }
        }
    }
}

#[derive(Clone)]
enum Entries {
    Leaf(Leaf),
    Branch(Branch),
}

#[derive(Clone)]
struct Node {
    kind: TreeKind,
    entries: Entries,
    edge: Edge,
}

impl Node {
    /// Whether `Forest::take` moved this draft out. No real branch is empty.
    fn taken(&self) -> bool {
        matches!(&self.entries, Entries::Branch(children) if children.is_empty())
    }
}

/// File data queued for a contiguous run of whole 4 KiB pages.
enum DataBytes<'a> {
    Owned(Vec<u8>),
    /// Borrowed directly from the caller's write buffer; sent before `suspend()`.
    Borrowed(&'a [u8]),
}

impl DataBytes<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Owned(bytes) => bytes.len(),
            Self::Borrowed(bytes) => bytes.len(),
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Borrowed(bytes) => bytes,
        }
    }
}

/// Saved value bytes for undoing an in-place same-length overwrite in a leaf.
/// Inline up to 128 bytes so regular/directory inode updates never heap-allocate.
enum SavedValue {
    /// Replacement appended new bytes; old bytes remain intact at `old_span`.
    Appended,
    Inline {
        len: u8,
        bytes: [u8; 128],
    },
    Heap(Vec<u8>),
}

impl SavedValue {
    fn from_slice(slice: &[u8]) -> Self {
        if slice.len() <= 128 {
            let mut bytes = [0u8; 128];
            bytes[..slice.len()].copy_from_slice(slice);
            Self::Inline {
                len: slice.len() as u8,
                bytes,
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }
}

/// One reversible mutation to a pre-mark draft node (`id < owned`), replayed
/// in reverse order by `Forest::rewind`.
enum NodeUndo {
    LeafInsert {
        id: usize,
        index: usize,
        old_bytes_len: usize,
        old_minimum: Option<Key>,
        old_data_blocks: u64,
    },
    LeafReplace {
        id: usize,
        index: usize,
        old_span: Span,
        old_value: SavedValue,
        old_bytes_len: usize,
        old_dead: usize,
        old_data_blocks: u64,
    },
    LeafRemove {
        id: usize,
        index: usize,
        removed: Vec<Span>,
        old_dead: usize,
        old_minimum: Option<Key>,
        old_data_blocks: u64,
    },
    BranchSet {
        id: usize,
        child_index: usize,
        old_child: Edge,
        old_minimums_clean: bool,
        old_edge_minimum: Option<Key>,
        old_edge_data_blocks: u64,
    },
    RestoreNode {
        id: usize,
        node: Node,
    },
}

pub(crate) struct Forest<'a, D> {
    pub device: &'a mut D,
    pub base: &'a Root,
    pub generation: u64,
    nodes: Vec<Node>,
    pub retired: BTreeSet<u64>,
    /// Blocks added to `retired` by this forest, in order, so a mark records
    /// a length instead of copying the set.
    retired_log: Vec<u64>,
    reads: usize,
    drafts: usize,
    cache: Option<&'a mut Cache>,
    /// File data runs the current operation wrote, in order: `(first_block, bytes)`
    /// where `bytes.len()` is a positive multiple of `BLOCK_BYTES`. Reads of
    /// these blocks are served from here. An eager plan publishes them; a batch
    /// sends them once it accepts the operation (`send_data`), so a refused one
    /// never reaches the device.
    data_runs: Vec<(u64, DataBytes<'a>)>,
    /// Total 4 KiB pages currently held in `data_runs`.
    held_data_pages: usize,
    /// Data pages this batch has already sent to the device.
    sent: usize,
    /// Drafts left after the last `compact`.
    compacted: usize,
    /// Drafts from this index on were made since the last mark, so no rewind
    /// restores them and an edit may move them out instead of copying them.
    owned: usize,
    /// When enabled (for transactional batches with single live roots), edits
    /// mutate existing draft nodes in place and record reversible undo entries
    /// for `id < owned` instead of cloning whole leaves and branches on every op.
    in_place: bool,
    undo_log: Vec<NodeUndo>,
    /// Incremented whenever any structural change occurs (new draft allocated,
    /// compact, rewind, take) so `draft_fingers` stay valid only while tree
    /// topology is unchanged.
    structure_epoch: u64,
    /// 4-slot leaf finger cache for draft trees (e.g. parent inode leaf,
    /// dirent leaf, newest child/extent leaf).
    draft_fingers: [Option<DraftFinger>; 4],
}

#[derive(Clone, Copy)]
struct DraftFinger {
    root_id: usize,
    kind: TreeKind,
    leaf_id: usize,
    epoch: u64,
    rightmost: bool,
}

/// A forest's own state between the operations of a batch: everything except
/// the borrowed device, base root, and cache. The base root does not change
/// while a batch is open, so a resumed forest continues where it stopped.
#[derive(Default)]
pub(crate) struct Drafts {
    generation: u64,
    nodes: Vec<Node>,
    retired: BTreeSet<u64>,
    reads: usize,
    drafts: usize,
    sent: usize,
    compacted: usize,
    in_place: bool,
    undo_log: Vec<NodeUndo>,
    structure_epoch: u64,
    draft_fingers: [Option<DraftFinger>; 4],
}

impl Drafts {
    /// Whether these drafts were built on `base`, the only root they resume on.
    pub fn follows(&self, base: &Root) -> bool {
        Some(self.generation) == base.generation.checked_add(1)
    }
}

/// Where a forest stood before one operation, so that a failed or refused
/// operation leaves no trace. Drafts and data pages are only appended, so
/// undoing them truncates; `retired` is the one set an edit adds to, and its
/// additions are undone from the log.
pub(crate) struct Mark {
    nodes: usize,
    retired: usize,
    reads: usize,
    drafts: usize,
    data_runs: usize,
    held_data_pages: usize,
    undo_log: usize,
}

/// Result of mutating one subtree node without heap-allocating for the
/// overwhelming unchanged or single-edge case.
enum Edges {
    /// Draft node was mutated in place and its `(link, minimum, level, data_blocks)`
    /// edge did not change, so ancestor branches need no update.
    Unchanged,
    /// Node was replaced (or mutated in place with updated edge) by one edge.
    One(Edge),
    /// Node split into multiple edges (or emptied).
    Many(Vec<Edge>),
}

/// What a removal descent did to the node it visited.
enum Removal {
    /// The key is not in the tree, so the node is unchanged.
    Absent,
    /// The key is the leaf's only record; removing it would drop nodes.
    EmptiesLeaf,
    /// Replacement edges that take the node's place in its parent.
    Replaced(Edges),
}

/// Internal result of a single-leaf conditional range removal descent.
enum RunStep {
    Fallback,
    Rejected,
    EmptiesLeaf,
    Replaced(Edges),
}

/// Public result of `Forest::remove_run_if`.
pub(crate) enum RunOutcome {
    /// Every record in `[low, high)` sat in one leaf, was accepted, and was removed.
    Removed(Edge),
    /// Every record in `[low, high)` sat in one leaf and `accept` rejected it; nothing changed.
    Rejected,
    /// Range was empty, spanned leaves, or could not drop its leaf in place; nothing changed.
    Fallback,
}

impl<'a, D: BlockDevice> Forest<'a, D> {
    #[cfg(any(test, feature = "fuzzing"))]
    pub fn new(device: &'a mut D, base: &'a Root) -> Result<Self> {
        Self::cached(device, base, None)
    }

    pub fn cached(device: &'a mut D, base: &'a Root, cache: Option<&'a mut Cache>) -> Result<Self> {
        Ok(Self {
            device,
            base,
            cache,
            generation: base.generation.checked_add(1).ok_or(Error::LimitExceeded)?,
            nodes: Vec::new(),
            retired: BTreeSet::new(),
            retired_log: Vec::new(),
            reads: 0,
            drafts: 0,
            data_runs: Vec::new(),
            held_data_pages: 0,
            sent: 0,
            compacted: 0,
            owned: 0,
            in_place: false,
            undo_log: Vec::new(),
            structure_epoch: 0,
            draft_fingers: [None; 4],
        })
    }

    #[inline]
    fn invalidate_draft_fingers(&mut self) {
        self.structure_epoch = self.structure_epoch.wrapping_add(1);
        self.draft_fingers = [None; 4];
    }

    #[inline]
    fn remember_draft_finger(
        &mut self,
        root_id: usize,
        kind: TreeKind,
        leaf_id: usize,
        rightmost: bool,
    ) {
        let entry = DraftFinger {
            root_id,
            kind,
            leaf_id,
            epoch: self.structure_epoch,
            rightmost,
        };
        // Update in place if this leaf is already tracked, else shift into slot 0.
        for slot in &mut self.draft_fingers {
            if let Some(existing) = slot
                && existing.root_id == root_id
                && existing.kind == kind
                && existing.leaf_id == leaf_id
                && existing.epoch == entry.epoch
            {
                existing.rightmost = rightmost;
                return;
            }
        }
        self.draft_fingers.rotate_right(1);
        self.draft_fingers[0] = Some(entry);
    }

    /// Enable undo-logged in-place mutation of existing draft nodes for
    /// single-owner transactional batches.
    pub fn enable_in_place_undo(&mut self) {
        self.in_place = true;
    }

    /// Continue a suspended forest against the same base root.
    /// See `Drafts::follows`.
    pub fn resume(
        device: &'a mut D,
        base: &'a Root,
        cache: Option<&'a mut Cache>,
        drafts: Drafts,
    ) -> Result<Self> {
        if !drafts.follows(base) {
            return Err(Error::InvalidInput("batch resumed against another root"));
        }
        Ok(Self {
            // Earlier operations' drafts hang from the batch's saved roots.
            owned: drafts.nodes.len(),
            device,
            base,
            cache,
            generation: drafts.generation,
            nodes: drafts.nodes,
            retired: drafts.retired,
            retired_log: Vec::new(),
            reads: drafts.reads,
            drafts: drafts.drafts,
            data_runs: Vec::new(),
            held_data_pages: 0,
            sent: drafts.sent,
            compacted: drafts.compacted,
            in_place: drafts.in_place,
            undo_log: drafts.undo_log,
            structure_epoch: drafts.structure_epoch,
            draft_fingers: drafts.draft_fingers,
        })
    }

    /// Release the borrows and keep the rest for the next operation.
    pub fn suspend(mut self) -> Drafts {
        self.undo_log.clear();
        Drafts {
            generation: self.generation,
            nodes: self.nodes,
            retired: self.retired,
            reads: self.reads,
            drafts: self.drafts,
            sent: self.sent,
            compacted: self.compacted,
            in_place: self.in_place,
            undo_log: self.undo_log,
            structure_epoch: self.structure_epoch,
            draft_fingers: self.draft_fingers,
        }
    }

    /// Whether `compact` would run for `at_least`.
    pub fn needs_compact(&self, at_least: usize) -> bool {
        self.nodes.len() >= at_least && self.nodes.len() >= 2 * self.compacted
    }

    /// Drop drafts that no longer hang from `roots` and renumber the rest.
    ///
    /// Every edit copies its path, so an operation in a batch leaves the
    /// previous copies of re-edited nodes behind. They are never written, but
    /// counted against the draft budget they sealed a batch of small-file
    /// operations every 150 files with 4% of its drafts live. Runs between
    /// operations, when no mark can refer to the old numbering, once there are
    /// `at_least` drafts and twice as many as after the last run.
    pub fn compact(&mut self, roots: &mut [&mut Edge], at_least: usize) {
        if self.nodes.len() < at_least || self.nodes.len() < 2 * self.compacted {
            return;
        }
        let mut live = vec![false; self.nodes.len()];
        let mut pending: Vec<usize> = roots
            .iter()
            .filter_map(|root| match root.link {
                Link::Draft(id) => Some(id),
                Link::Disk(_) => None,
            })
            .collect();
        while let Some(id) = pending.pop() {
            let Some(seen) = live.get_mut(id) else {
                continue;
            };
            if std::mem::replace(seen, true) {
                continue;
            }
            if let Entries::Branch(children) = &self.nodes[id].entries {
                pending.extend(children.iter().filter_map(|child| match child.link {
                    Link::Draft(id) => Some(id),
                    Link::Disk(_) => None,
                }));
            }
        }
        // Old id to new id, keeping creation order.
        let mut renumbered = vec![usize::MAX; self.nodes.len()];
        let mut next = 0;
        for (old, keep) in live.iter().enumerate() {
            if *keep {
                renumbered[old] = next;
                next += 1;
            }
        }
        let relink = |link: &mut Link| {
            if let Link::Draft(id) = link {
                *id = renumbered[*id];
            }
        };
        let nodes = std::mem::take(&mut self.nodes);
        for (old, mut node) in nodes.into_iter().enumerate() {
            if !live[old] {
                continue;
            }
            relink(&mut node.edge.link);
            if let Entries::Branch(children) = &mut node.entries {
                children.relink(relink);
            }
            self.nodes.push(node);
        }
        for root in roots {
            relink(&mut root.link);
        }
        self.drafts = self.nodes.len();
        self.compacted = self.nodes.len();
        self.owned = self.nodes.len();
        self.invalidate_draft_fingers();
    }

    pub fn mark(&mut self) -> Mark {
        self.owned = self.nodes.len();
        Mark {
            nodes: self.nodes.len(),
            retired: self.retired_log.len(),
            reads: self.reads,
            drafts: self.drafts,
            data_runs: self.data_runs.len(),
            held_data_pages: self.held_data_pages,
            undo_log: self.undo_log.len(),
        }
    }

    /// Undo everything since `mark`. Replays reversible in-place edits on
    /// pre-mark drafts in reverse order, then truncates newly appended drafts.
    pub fn rewind(&mut self, mark: Mark) {
        for entry in self.undo_log.drain(mark.undo_log..).rev() {
            match entry {
                NodeUndo::LeafInsert {
                    id,
                    index,
                    old_bytes_len,
                    old_minimum,
                    old_data_blocks,
                } => {
                    let node = &mut self.nodes[id];
                    if let Entries::Leaf(records) = &mut node.entries {
                        records.spans.remove(index);
                        records.bytes.truncate(old_bytes_len);
                    }
                    if let Some(min) = old_minimum {
                        node.edge.minimum = min;
                    }
                    node.edge.data_blocks = old_data_blocks;
                }
                NodeUndo::LeafReplace {
                    id,
                    index,
                    old_span,
                    old_value,
                    old_bytes_len,
                    old_dead,
                    old_data_blocks,
                } => {
                    let node = &mut self.nodes[id];
                    if let Entries::Leaf(records) = &mut node.entries {
                        match old_value {
                            SavedValue::Appended => {
                                records.bytes.truncate(old_bytes_len);
                            }
                            SavedValue::Inline { len, bytes } => {
                                let at = old_span.start as usize + usize::from(old_span.key);
                                records.bytes[at..at + usize::from(len)]
                                    .copy_from_slice(&bytes[..usize::from(len)]);
                            }
                            SavedValue::Heap(bytes) => {
                                let at = old_span.start as usize + usize::from(old_span.key);
                                records.bytes[at..at + bytes.len()].copy_from_slice(&bytes);
                            }
                        }
                        records.spans[index] = old_span;
                        records.dead = old_dead;
                    }
                    node.edge.data_blocks = old_data_blocks;
                }
                NodeUndo::LeafRemove {
                    id,
                    index,
                    removed,
                    old_dead,
                    old_minimum,
                    old_data_blocks,
                } => {
                    let node = &mut self.nodes[id];
                    if let Entries::Leaf(records) = &mut node.entries {
                        records.spans.splice(index..index, removed);
                        records.dead = old_dead;
                    }
                    if let Some(min) = old_minimum {
                        node.edge.minimum = min;
                    }
                    node.edge.data_blocks = old_data_blocks;
                }
                NodeUndo::BranchSet {
                    id,
                    child_index,
                    old_child,
                    old_minimums_clean,
                    old_edge_minimum,
                    old_edge_data_blocks,
                } => {
                    let node = &mut self.nodes[id];
                    if let Entries::Branch(children) = &mut node.entries {
                        children.undo_set(child_index, old_child, old_minimums_clean);
                    }
                    if let Some(min) = old_edge_minimum {
                        node.edge.minimum = min;
                    }
                    node.edge.data_blocks = old_edge_data_blocks;
                }
                NodeUndo::RestoreNode { id, node } => {
                    self.nodes[id] = node;
                }
            }
        }
        self.nodes.truncate(mark.nodes);
        for block in self.retired_log.drain(mark.retired..) {
            self.retired.remove(&block);
        }
        self.reads = mark.reads;
        self.drafts = mark.drafts;
        self.data_runs.truncate(mark.data_runs);
        self.held_data_pages = mark.held_data_pages;
        self.invalidate_draft_fingers();
    }

    /// Page loads counted against this transaction. A read-only operation on
    /// an open batch runs against its own budget and then restores this.
    pub fn reads(&self) -> usize {
        self.reads
    }

    pub fn set_reads(&mut self, reads: usize) {
        self.reads = reads;
    }

    /// Queue a data page for `block`, once.
    pub fn write_data(&mut self, block: u64, page: Page) -> Result<()> {
        self.push_data_run(block, DataBytes::Owned((page.0 as Box<[u8]>).into_vec()))
    }

    /// Queue a borrowed contiguous run of whole 4 KiB data pages starting at `block`.
    pub fn write_data_slice(&mut self, block: u64, bytes: &'a [u8]) -> Result<()> {
        self.push_data_run(block, DataBytes::Borrowed(bytes))
    }

    fn push_data_run(&mut self, block: u64, bytes: DataBytes<'a>) -> Result<()> {
        if bytes.len() == 0 || !bytes.len().is_multiple_of(BLOCK_BYTES) {
            return Err(Error::InvalidInput("data run is not whole pages"));
        }
        let pages = bytes.len() / BLOCK_BYTES;
        let end = block
            .checked_add(pages as u64)
            .ok_or(Error::InvalidInput("data block offset overflow"))?;
        for (existing_start, existing_bytes) in &self.data_runs {
            let existing_end = *existing_start + (existing_bytes.len() / BLOCK_BYTES) as u64;
            if block < existing_end && *existing_start < end {
                return Err(Error::InvalidInput("data block written twice in a plan"));
            }
        }
        self.data_runs.push((block, bytes));
        self.held_data_pages += pages;
        Ok(())
    }

    /// Data pages held for the current plan plus those the batch sent.
    pub fn data_pages(&self) -> usize {
        self.held_data_pages + self.sent
    }

    /// Data pages held for the current plan.
    pub fn held_pages(&self) -> usize {
        self.held_data_pages
    }

    /// Data pages the batch sent before this plan was sealed.
    pub fn sent_pages(&self) -> usize {
        self.sent
    }

    /// Send the held data pages to the device. They go to blocks this batch
    /// allocated and no durable root references, and the batch keeps those
    /// blocks allocated until it is sealed, so none is written twice before
    /// the flush that precedes the plan's roots. The device returns them to
    /// later reads.
    pub fn send_data(&mut self) -> Result<()> {
        self.held_data_pages = 0;
        for (block, bytes) in std::mem::take(&mut self.data_runs) {
            let pages = bytes.len() / BLOCK_BYTES;
            let offset = block
                .checked_mul(BLOCK_BYTES as u64)
                .ok_or(Error::InvalidInput("data block offset overflow"))?;
            match bytes {
                DataBytes::Borrowed(slice) => {
                    self.device.write_all_at(offset, slice)?;
                }
                DataBytes::Owned(bytes) => {
                    if pages == 1 {
                        let page: Box<[u8; BLOCK_BYTES]> = bytes
                            .into_boxed_slice()
                            .try_into()
                            .map_err(|_| Error::InvalidInput("data page length"))?;
                        self.device.write_page(offset, page)?;
                    } else {
                        self.device.write_all_at(offset, &bytes)?;
                    }
                }
            }
            self.sent += pages;
        }
        Ok(())
    }

    pub fn take_data(&mut self) -> Vec<(u64, Page)> {
        let mut out = Vec::with_capacity(self.held_data_pages);
        self.held_data_pages = 0;
        for (start, bytes) in std::mem::take(&mut self.data_runs) {
            match bytes {
                DataBytes::Owned(bytes) if bytes.len() == BLOCK_BYTES => {
                    if let Ok(page) = bytes.into_boxed_slice().try_into() {
                        out.push((start, Page(page)));
                        continue;
                    }
                    unreachable!("verified BLOCK_BYTES length");
                }
                other => {
                    for (index, chunk) in other
                        .as_slice()
                        .as_chunks::<BLOCK_BYTES>()
                        .0
                        .iter()
                        .enumerate()
                    {
                        out.push((start + index as u64, Page::from_prefix(chunk)));
                    }
                }
            }
        }
        out
    }

    /// Read file data at `offset`, seeing pages this transaction queued but has
    /// not written yet. A range the queued pages cover entirely skips the
    /// device, whose older bytes would all be overwritten. `run_end` is the
    /// device offset where the extent holding the range ends, and `next_run`
    /// where the file's next extent starts, when the caller looked it up.
    pub fn read_data(
        &mut self,
        offset: u64,
        out: &mut [u8],
        run_end: u64,
        next_run: Option<u64>,
    ) -> Result<()> {
        if self.data_runs.is_empty() {
            return self
                .device
                .read_data_exact_at(offset, out, run_end, next_run);
        }
        let block_bytes = BLOCK_BYTES as u64;
        let first = offset / block_bytes;
        let end = offset
            .saturating_add(out.len() as u64)
            .div_ceil(block_bytes);
        let mut queued = 0u64;
        for (run_start, run_bytes) in &self.data_runs {
            let run_end_block = *run_start + (run_bytes.len() / BLOCK_BYTES) as u64;
            let low = (*run_start).max(first);
            let high = run_end_block.min(end);
            if low < high {
                queued += high - low;
            }
        }
        if queued < end - first {
            self.device
                .read_data_exact_at(offset, out, run_end, next_run)?;
        }
        if queued == 0 {
            return Ok(());
        }
        let out_end = offset + out.len() as u64;
        for (run_start, run_bytes) in &self.data_runs {
            let run_byte_start = *run_start * block_bytes;
            let run_byte_end = run_byte_start + run_bytes.len() as u64;
            let low = run_byte_start.max(offset);
            let high = run_byte_end.min(out_end);
            if low < high {
                out[(low - offset) as usize..(high - offset) as usize].copy_from_slice(
                    &run_bytes.as_slice()
                        [(low - run_byte_start) as usize..(high - run_byte_start) as usize],
                );
            }
        }
        Ok(())
    }

    fn count_read(&mut self) -> Result<()> {
        self.reads = self.reads.checked_add(1).ok_or(Error::LimitExceeded)?;
        if self.reads > MAX_READS {
            return Err(Error::LimitExceeded);
        }
        Ok(())
    }

    /// Decode a single disk page against an explicit parent generation and
    /// expected level without loading sibling children. Used for uncached
    /// point lookups, floors, and bounded scans.
    fn disk_page_at(
        &mut self,
        reference: TreeRef,
        kind: TreeKind,
        parent_generation: u64,
        expected_level: Option<u8>,
    ) -> Result<(Edge, Leaf)> {
        self.count_read()?;
        let mut page = [0u8; BLOCK_BYTES];
        let offset = reference
            .block
            .checked_mul(BLOCK_BYTES as u64)
            .ok_or(Error::Corrupt("tree page offset overflow"))?;
        self.device.read_metadata_exact_at(offset, &mut page)?;
        let decoded = carryfs_ondisk::format::decode_page(
            &page,
            reference,
            &self.base.uuid,
            kind,
            parent_generation,
            expected_level,
            self.base.blocks,
        )?;
        let records = Leaf::from_view(&decoded)?;
        Ok((
            Edge {
                link: Link::Disk(reference),
                minimum: records.minimum(None),
                level: decoded.level,
                data_blocks: decoded.data_blocks,
            },
            records,
        ))
    }

    fn disk_page(&mut self, reference: TreeRef, kind: TreeKind) -> Result<(Edge, Leaf)> {
        self.disk_page_at(reference, kind, self.base.generation, None)
    }

    fn cached_node(&self, reference: TreeRef, kind: TreeKind) -> Option<&Node> {
        self.cache
            .as_ref()?
            .nodes
            .get(&(reference.block, reference.generation, kind))
    }

    fn remember(&mut self, reference: TreeRef, node: Node) {
        if let Some(cache) = self.cache.as_deref_mut() {
            cache.insert(reference, node);
        }
    }

    /// The page's own edge. A leaf read for it is cached whole, since it is decoded anyway.
    fn summary(&mut self, reference: TreeRef, kind: TreeKind) -> Result<Edge> {
        if let Some(edge) = self
            .cached_node(reference, kind)
            .map(|node| node.edge.clone())
        {
            self.count_read()?;
            return Ok(edge);
        }
        let (edge, records) = self.disk_page(reference, kind)?;
        if edge.level == 0 {
            let node = Node {
                kind,
                entries: Entries::Leaf(records),
                edge: edge.clone(),
            };
            self.remember(reference, node);
        }
        Ok(edge)
    }

    pub fn root(&mut self, reference: TreeRef, kind: TreeKind) -> Result<Edge> {
        self.summary(reference, kind)
    }

    /// Lend the node behind `edge` to `read`, with the same read counting and
    /// edge checks as `load` but without copying it. Reads walk many nodes to
    /// use one entry of each; copying whole branches for that was a quarter of
    /// the time of a file creation.
    fn read_node<T>(
        &mut self,
        edge: &Edge,
        kind: TreeKind,
        read: impl FnOnce(&Node) -> T,
    ) -> Result<T> {
        match edge.link {
            Link::Draft(id) => self
                .nodes
                .get(id)
                .filter(|node| node.kind == kind && !node.taken())
                .map(read)
                .ok_or(Error::InvalidInput("unknown draft tree node")),
            Link::Disk(reference) => {
                if self.cached_node(reference, kind).is_none() {
                    let node = self.load_disk(reference, edge, kind)?;
                    return Ok(read(&node));
                }
                self.count_read()?;
                let node = self
                    .cached_node(reference, kind)
                    .ok_or(Error::InvalidInput("cached tree node vanished"))?;
                // A cached node was verified against the edge that first reached it.
                if node.edge.minimum != edge.minimum
                    || node.edge.level != edge.level
                    || node.edge.data_blocks != edge.data_blocks
                {
                    return Err(Error::Corrupt("tree edge does not match its page"));
                }
                Ok(read(node))
            }
        }
    }

    fn load(&mut self, edge: &Edge, kind: TreeKind) -> Result<Node> {
        match edge.link {
            Link::Draft(id) => self
                .nodes
                .get(id)
                .filter(|node| node.kind == kind && !node.taken())
                .cloned()
                .ok_or(Error::InvalidInput("unknown draft tree node")),
            Link::Disk(reference) => {
                let node = match self.cached_node(reference, kind).cloned() {
                    Some(node) => {
                        self.count_read()?;
                        node
                    }
                    None => self.load_disk(reference, edge, kind)?,
                };
                // A cached node was verified against the edge that first reached it.
                if node.edge.minimum != edge.minimum
                    || node.edge.level != edge.level
                    || node.edge.data_blocks != edge.data_blocks
                {
                    return Err(Error::Corrupt("tree edge does not match its page"));
                }
                Ok(node)
            }
        }
    }

    /// `load` for an edit that replaces the node at `edge`. A draft made since
    /// the last mark hangs only from that edge, which the edit supersedes, so
    /// it is moved out rather than copied; copying it was 14% of the time to
    /// create a small file in a batch. It leaves an empty branch that `load`
    /// and `read_node` refuse, so a stale edge to it fails instead of reading
    /// the wrong node or an empty tree.
    fn take(&mut self, edge: &Edge, kind: TreeKind) -> Result<Node> {
        let Link::Draft(id) = edge.link else {
            return self.load(edge, kind);
        };
        if id < self.owned {
            return self.load(edge, kind);
        }
        let node = self
            .nodes
            .get_mut(id)
            .filter(|node| node.kind == kind && !node.taken())
            .ok_or(Error::InvalidInput("unknown draft tree node"))?;
        let taken = Node {
            kind,
            entries: Entries::Branch(Branch::default()),
            edge: node.edge.clone(),
        };
        let moved = std::mem::replace(node, taken);
        self.invalidate_draft_fingers();
        Ok(moved)
    }

    /// Put an unmodified node back into its owned draft slot after `take`,
    /// when an operation decides not to replace it (e.g. `Absent` / `EmptiesLeaf`).
    fn restore(&mut self, edge: &Edge, node: Node) {
        if let Link::Draft(id) = edge.link
            && id >= self.owned
            && let Some(slot) = self.nodes.get_mut(id)
        {
            *slot = node;
        }
    }

    fn load_disk(&mut self, reference: TreeRef, edge: &Edge, kind: TreeKind) -> Result<Node> {
        let (actual, records) = self.disk_page(reference, kind)?;
        if actual.minimum != edge.minimum
            || actual.level != edge.level
            || actual.data_blocks != edge.data_blocks
        {
            return Err(Error::Corrupt("tree edge does not match its page"));
        }
        let entries = if edge.level == 0 {
            Entries::Leaf(records)
        } else {
            // Every child summary is checked below. Start only those exact
            // reads, avoiding guessed windows over intervening file data.
            if self.cache.is_some() && self.device.mode() == crate::MountMode::ReadOnly {
                let mut run: Option<(u64, usize)> = None;
                for (_, value) in records.iter() {
                    let child = tree_ref(value)?;
                    if child.generation > reference.generation {
                        return Err(Error::Corrupt("child generation exceeds parent"));
                    }
                    if self.cached_node(child, kind).is_some() {
                        continue;
                    }
                    let offset = child
                        .block
                        .checked_mul(BLOCK_BYTES as u64)
                        .ok_or(Error::Corrupt("tree page offset overflow"))?;
                    match run {
                        Some((start, len))
                            if start.checked_add(len as u64) == Some(offset) && len < 64 * 1024 =>
                        {
                            run = Some((start, len + BLOCK_BYTES));
                        }
                        Some((start, len)) => {
                            self.device.prefetch_metadata(start, len)?;
                            run = Some((offset, BLOCK_BYTES));
                        }
                        None => run = Some((offset, BLOCK_BYTES)),
                    }
                }
                if let Some((start, len)) = run {
                    self.device.prefetch_metadata(start, len)?;
                }
            }
            let mut children = Vec::with_capacity(records.len());
            let mut total = 0u64;
            for (key, value) in records.iter() {
                let child_ref = tree_ref(value)?;
                if child_ref.generation > reference.generation {
                    return Err(Error::Corrupt("child generation exceeds parent"));
                }
                let child = self.summary(child_ref, kind)?;
                if child.minimum.as_ref() != key
                    || child.minimum.is_empty()
                    || child.level + 1 != edge.level
                {
                    return Err(Error::Corrupt("child minimum or level mismatch"));
                }
                total = total
                    .checked_add(child.data_blocks)
                    .ok_or(Error::Corrupt("subtree total overflow"))?;
                children.push(child);
            }
            if total != edge.data_blocks {
                return Err(Error::Corrupt("subtree total mismatch"));
            }
            Entries::Branch(children.into())
        };
        let node = Node {
            kind,
            entries,
            edge: actual,
        };
        if self.cache.is_some() {
            self.remember(reference, node.clone());
        }
        Ok(node)
    }

    pub fn retire_root(&mut self, edge: &Edge) {
        if let Link::Disk(reference) = edge.link
            && self.retired.insert(reference.block)
        {
            self.retired_log.push(reference.block);
        }
    }

    fn leaf(&mut self, kind: TreeKind, records: Leaf) -> Result<Edge> {
        // The real address is assigned at seal; this validates input and totals.
        let total = leaf_data_blocks(
            TreeRef {
                block: 512,
                generation: self.generation,
            },
            &self.base.uuid,
            kind,
            &records.slices(),
            self.base.blocks,
        )?;
        let minimum = records.minimum(None);
        self.draft(kind, Entries::Leaf(records), minimum, 0, total)
    }

    fn branch(&mut self, kind: TreeKind, children: Vec<Edge>) -> Result<Edge> {
        if children.len() == 1 {
            return Ok(children[0].clone());
        }
        let first = children
            .first()
            .ok_or(Error::InvalidInput("empty internal node"))?;
        let level = first
            .level
            .checked_add(1)
            .filter(|level| *level <= 7)
            .ok_or(Error::LimitExceeded)?;
        let mut total = 0u64;
        let mut last: Option<&[u8]> = None;
        for child in &children {
            if child.minimum.is_empty()
                || child.level + 1 != level
                || last.is_some_and(|key| key >= child.minimum.as_ref())
            {
                return Err(Error::InvalidInput("unordered or uneven internal children"));
            }
            total = total
                .checked_add(child.data_blocks)
                .filter(|total| *total <= self.base.blocks)
                .ok_or(Error::Corrupt("subtree total exceeds volume"))?;
            last = Some(&child.minimum);
        }
        let minimum = first.minimum.clone();
        self.draft(
            kind,
            Entries::Branch(children.into()),
            minimum,
            level,
            total,
        )
    }

    fn draft(
        &mut self,
        kind: TreeKind,
        entries: Entries,
        minimum: Key,
        level: u8,
        data_blocks: u64,
    ) -> Result<Edge> {
        self.drafts = self.drafts.saturating_add(1);
        if self.drafts > MAX_DRAFTS {
            return Err(Error::LimitExceeded);
        }
        let edge = Edge {
            link: Link::Draft(self.nodes.len()),
            minimum,
            level,
            data_blocks,
        };
        self.nodes.push(Node {
            kind,
            entries,
            edge: edge.clone(),
        });
        self.invalidate_draft_fingers();
        Ok(edge)
    }

    fn pack_leaves(&mut self, kind: TreeKind, records: Leaf, append: bool) -> Result<Vec<Edge>> {
        let bytes = |index: &usize| records.record_bytes(*index);
        let all: Vec<usize> = (0..records.len()).collect();
        if all.iter().any(|index| bytes(index) > PAYLOAD) {
            return Err(Error::InvalidInput("oversized tree record"));
        }
        let mut chunks = pack(all, bytes, 1, append);
        // Most edits do not split their page, and keep the leaf as it is.
        if chunks.len() == 1 {
            return if records.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![self.leaf(kind, records)?])
            };
        }
        chunks.retain(|chunk| !chunk.is_empty());
        chunks
            .into_iter()
            .map(|chunk| {
                let chunk =
                    Leaf::from_records(chunk.into_iter().map(|index| records.record(index)))?;
                self.leaf(kind, chunk)
            })
            .collect()
    }

    fn pack_branches(
        &mut self,
        kind: TreeKind,
        children: Vec<Edge>,
        append: bool,
    ) -> Result<Vec<Edge>> {
        let bytes = |child: &Edge| 20 + child.minimum.len();
        // Every three children fit, so an overflowed chunk can give up two.
        if children.iter().any(|child| bytes(child) > PAYLOAD / 3) {
            return Err(Error::InvalidInput("oversized child key"));
        }
        pack(children, bytes, 2, append)
            .into_iter()
            .map(|chunk| self.branch(kind, chunk))
            .collect()
    }

    pub fn lookup(&mut self, root: &Edge, kind: TreeKind, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.lookup_with(root, kind, key, |value| Ok(value.to_vec()))
    }

    /// Point lookup starting from a published disk root, checking the finger
    /// cache before resolving the root node summary.
    pub fn lookup_root_with<T>(
        &mut self,
        root_ref: TreeRef,
        kind: TreeKind,
        key: &[u8],
        mut read: impl FnMut(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        if let Some(found) = self.lookup_at_finger_ref(root_ref, kind, key, &mut read)? {
            return found.transpose();
        }
        if self.cache.is_none() {
            return self.floor_disk_uncached(root_ref, None, kind, key, |found, value| {
                (found == key).then(|| read(value)).transpose()
            });
        }
        let root = self.root(root_ref, kind)?;
        self.lookup_with(&root, kind, key, read)
    }

    /// Decode a value while its leaf is borrowed, avoiding an intermediate copy.
    pub fn lookup_with<T>(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        key: &[u8],
        mut read: impl FnMut(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        match root.link {
            Link::Disk(root_ref) => {
                if let Some(found) = self.lookup_at_finger_ref(root_ref, kind, key, &mut read)? {
                    return found.transpose();
                }
            }
            Link::Draft(root_id) => {
                let epoch = self.structure_epoch;
                for finger in self.draft_fingers.into_iter().flatten() {
                    if finger.root_id != root_id || finger.kind != kind || finger.epoch != epoch {
                        continue;
                    }
                    let Some(node) = self.nodes.get(finger.leaf_id) else {
                        continue;
                    };
                    if node.kind != kind || node.taken() {
                        continue;
                    }
                    if let Entries::Leaf(records) = &node.entries
                        && let Some(last) = records.len().checked_sub(1)
                        && fast_cmp(key, records.key(0)).is_ge()
                        && (finger.rightmost || fast_cmp(key, records.key(last)).is_le())
                    {
                        let found = records
                            .search(key)
                            .ok()
                            .map(|index| read(records.record(index).1));
                        return found.transpose();
                    }
                }
                // Zero-clone draft descent until we reach a draft leaf or a disk link.
                let mut id = root_id;
                let mut rightmost = true;
                let disk_edge = loop {
                    let node = self
                        .nodes
                        .get(id)
                        .filter(|node| node.kind == kind && !node.taken())
                        .ok_or(Error::InvalidInput("unknown draft tree node"))?;
                    match &node.entries {
                        Entries::Leaf(records) => {
                            let found = records
                                .search(key)
                                .ok()
                                .map(|index| read(records.record(index).1));
                            self.remember_draft_finger(root_id, kind, id, rightmost);
                            return found.transpose();
                        }
                        Entries::Branch(children) => {
                            let index = children
                                .partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le());
                            let Some(index) = index.checked_sub(1) else {
                                return Ok(None);
                            };
                            rightmost &= index + 1 == children.len();
                            match children[index].link {
                                Link::Draft(next_id) => id = next_id,
                                Link::Disk(_) => break children[index].clone(),
                            }
                        }
                    }
                };
                return self.lookup_disk_loop(root.link, disk_edge, kind, key, read);
            }
        }
        self.lookup_disk_loop(root.link, root.clone(), kind, key, read)
    }

    /// Uncached read-only descent from the published root `reference` to the
    /// record with the greatest key at most `key`. Decodes each page on the
    /// stack without allocating a `Leaf` or loading sibling summaries. The root
    /// page must match `root` when the caller has already read its edge.
    fn floor_disk_uncached<T>(
        &mut self,
        mut reference: TreeRef,
        root: Option<&Edge>,
        kind: TreeKind,
        key: &[u8],
        mut read: impl FnMut(&[u8], &[u8]) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut parent_generation = self.base.generation;
        let mut expected_level = root.map(|edge| edge.level);
        let mut expected_blocks = root.map(|edge| edge.data_blocks);
        let mut page = [0u8; BLOCK_BYTES];
        let mut min_buf = [0u8; 512];
        let mut min_heap: Option<Key> = None;
        let mut min_len: Option<usize> = root.map(|edge| {
            let min = &edge.minimum[..];
            if min.len() <= min_buf.len() {
                min_buf[..min.len()].copy_from_slice(min);
                min.len()
            } else {
                min_heap = Some(Key::from(min));
                usize::MAX
            }
        });
        loop {
            self.count_read()?;
            let offset = reference
                .block
                .checked_mul(BLOCK_BYTES as u64)
                .ok_or(Error::Corrupt("tree page offset overflow"))?;
            self.device.read_metadata_exact_at(offset, &mut page)?;
            let decoded = carryfs_ondisk::format::decode_page(
                &page,
                reference,
                &self.base.uuid,
                kind,
                parent_generation,
                expected_level,
                self.base.blocks,
            )?;
            if let Some(len) = min_len {
                let expected = if len == usize::MAX {
                    min_heap.as_deref().unwrap_or(&[])
                } else {
                    &min_buf[..len]
                };
                let actual_min = decoded.records().next().map_or(&[][..], |(k, _)| k);
                if actual_min != expected {
                    return Err(Error::Corrupt("tree edge does not match its page"));
                }
            }
            if let Some(blocks) = expected_blocks
                && decoded.data_blocks != blocks
            {
                return Err(Error::Corrupt("tree edge does not match its page"));
            }
            let Some((_, mut records)) = decoded.floor_record(key, fast_cmp, &mut []) else {
                return Ok(None);
            };
            let (found_key, found_val) =
                records.next().ok_or(Error::Corrupt("tree page record"))?;
            if decoded.level == 0 {
                return read(found_key, found_val);
            }
            if found_key.is_empty() {
                return Err(Error::Corrupt("child minimum or level mismatch"));
            }
            let child_ref = tree_ref(found_val)?;
            if child_ref.generation > reference.generation {
                return Err(Error::Corrupt("child generation exceeds parent"));
            }
            parent_generation = reference.generation;
            reference = child_ref;
            expected_level = Some(decoded.level - 1);
            if found_key.len() <= min_buf.len() {
                min_buf[..found_key.len()].copy_from_slice(found_key);
                min_len = Some(found_key.len());
                min_heap = None;
            } else {
                min_heap = Some(Key::from(found_key));
                min_len = Some(usize::MAX);
            }
            expected_blocks = None;
        }
    }

    fn lookup_disk_loop<T>(
        &mut self,
        root_link: Link,
        mut edge: Edge,
        kind: TreeKind,
        key: &[u8],
        mut read: impl FnMut(&[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        // Uncached read-only descent: read only the single child along the
        // search path instead of loading every sibling summary in `load_disk`.
        if self.cache.is_none()
            && let Link::Disk(reference) = edge.link
        {
            return self.floor_disk_uncached(reference, Some(&edge), kind, key, |found, value| {
                (found == key).then(|| read(value)).transpose()
            });
        }
        loop {
            // A leaf answers with what it holds; a branch names the child to
            // read next, or has no child that could hold the key.
            let step = self.read_node(&edge, kind, |node| match &node.entries {
                Entries::Leaf(records) => Err(Some(
                    records
                        .search(key)
                        .ok()
                        .map(|index| read(records.record(index).1)),
                )),
                Entries::Branch(children) => {
                    let index =
                        children.partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le());
                    match index.checked_sub(1) {
                        Some(index) => Ok(children[index].clone()),
                        None => Err(None),
                    }
                }
            })?;
            match step {
                Ok(child) => edge = child,
                Err(None) => return Ok(None),
                Err(Some(found)) => {
                    if let (Link::Disk(root), Link::Disk(leaf), Some(cache)) =
                        (root_link, edge.link, self.cache.as_deref_mut())
                    {
                        cache.finger = Some(Finger { root, kind, leaf });
                    }
                    return found.transpose();
                }
            }
        }
    }

    /// Answer a lookup from the leaf the last one ended in, when `root` is
    /// the published root that lookup descended from and `key` lies between
    /// the leaf's first and last keys. Leaves of one tree hold disjoint key
    /// ranges, so the key is in that leaf or nowhere. `None` means the
    /// descent has to run.
    fn lookup_at_finger_ref<T>(
        &mut self,
        root: TreeRef,
        kind: TreeKind,
        key: &[u8],
        read: &mut impl FnMut(&[u8]) -> T,
    ) -> Result<Option<Option<T>>> {
        let Some(cache) = self.cache.as_deref() else {
            return Ok(None);
        };
        let Some(finger) = cache
            .finger
            .filter(|finger| finger.root == root && finger.kind == kind)
        else {
            return Ok(None);
        };
        let Some(Entries::Leaf(records)) = cache
            .nodes
            .get(&(finger.leaf.block, finger.leaf.generation, kind))
            .map(|node| &node.entries)
        else {
            return Ok(None);
        };
        let Some(last) = records.len().checked_sub(1) else {
            return Ok(None);
        };
        if fast_cmp(key, records.key(0)).is_lt() || fast_cmp(key, records.key(last)).is_gt() {
            return Ok(None);
        }
        let found = records
            .search(key)
            .ok()
            .map(|index| read(records.record(index).1));
        self.count_read()?;
        Ok(Some(found))
    }

    /// The record with the greatest key less than or equal to `key`.
    #[cfg(test)]
    pub fn floor(&mut self, root: &Edge, kind: TreeKind, key: &[u8]) -> Result<Option<Record>> {
        self.floor_with(root, kind, key, |k, v| Ok((k.to_vec(), v.to_vec())))
    }

    /// Zero-allocation version of [`Self::floor`], decoding the matching
    /// `(key, value)` directly while its leaf is borrowed. Checks the finger
    /// cache first and decodes uncached pages on the stack.
    pub fn floor_with<T>(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        key: &[u8],
        mut read: impl FnMut(&[u8], &[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        if let Link::Disk(root_ref) = root.link
            && let Some(cache) = self.cache.as_deref()
            && let Some(finger) = cache
                .finger
                .filter(|finger| finger.root == root_ref && finger.kind == kind)
            && let Some(Entries::Leaf(records)) = cache
                .nodes
                .get(&(finger.leaf.block, finger.leaf.generation, kind))
                .map(|node| &node.entries)
            && let Some(last) = records.len().checked_sub(1)
            && fast_cmp(key, records.key(0)).is_ge()
            && fast_cmp(key, records.key(last)).is_le()
        {
            let index = records
                .partition_point(|candidate| fast_cmp(candidate, key).is_le())
                .saturating_sub(1);
            let (found_key, found_val) = records.record(index);
            let value = read(found_key, found_val)?;
            self.count_read()?;
            return Ok(Some(value));
        }
        if self.cache.is_none()
            && let Link::Disk(reference) = root.link
        {
            return self.floor_disk_uncached(reference, Some(root), kind, key, |found, value| {
                read(found, value).map(Some)
            });
        }
        let mut edge = root.clone();
        loop {
            let step = self.read_node(&edge, kind, |node| match &node.entries {
                Entries::Leaf(records) => {
                    let index =
                        records.partition_point(|candidate| fast_cmp(candidate, key).is_le());
                    Err(index.checked_sub(1).map(|index| {
                        let (k, v) = records.record(index);
                        read(k, v)
                    }))
                }
                // Each child's minimum is at most `key` and the next child's
                // exceeds it, so the floor lies in this child.
                Entries::Branch(children) => {
                    let index =
                        children.partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le());
                    match index.checked_sub(1) {
                        Some(index) => Ok(children[index].clone()),
                        None => Err(None),
                    }
                }
            })?;
            match step {
                Ok(child) => edge = child,
                Err(found) => {
                    if let (Link::Disk(root_ref), Link::Disk(leaf), Some(cache)) =
                        (root.link, edge.link, self.cache.as_deref_mut())
                    {
                        cache.finger = Some(Finger {
                            root: root_ref,
                            kind,
                            leaf,
                        });
                    }
                    return found.transpose();
                }
            }
        }
    }

    /// Return a bounded ordered page. Start is inclusive.
    pub fn scan(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        start: &[u8],
        limit: usize,
    ) -> Result<Vec<Record>> {
        self.scan_before(root, kind, start, None, limit)
    }

    /// `scan`, stopping before the first key at or past `end`, so a caller
    /// looking for one object's records does not copy its neighbours'.
    pub fn scan_before(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<Record>> {
        let mut out = Vec::new();
        self.scan_before_with(root, kind, start, end, limit, |key, value| {
            out.push((key.to_vec(), value.to_vec()));
            Ok(true)
        })?;
        Ok(out)
    }

    /// Streaming range scan starting directly from a published disk root,
    /// avoiding a separate `root()` read when uncached. Returns the validated
    /// root `Edge` so callers can reuse it for any follow-up lookups.
    pub fn scan_root_before_with(
        &mut self,
        root_ref: TreeRef,
        kind: TreeKind,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<Edge> {
        if self.cache.is_some() {
            let root = self.root(root_ref, kind)?;
            self.scan_before_with(&root, kind, start, end, limit, visit)?;
            return Ok(root);
        }
        let past = |key: &[u8]| end.is_some_and(|end| fast_cmp(key, end).is_ge());
        if limit > 64 {
            return Err(Error::LimitExceeded);
        }
        let mut count = 0usize;
        let mut last_key: Option<Key> = None;
        let mut ended = false;
        let mut root_edge: Option<Edge> = None;
        struct ScanFrame {
            reference: TreeRef,
            parent_generation: u64,
            expected_level: Option<u8>,
            expected_min: Option<Key>,
            expected_blocks: Option<u64>,
        }
        let mut pending = vec![ScanFrame {
            reference: root_ref,
            parent_generation: self.base.generation,
            expected_level: None,
            expected_min: None,
            expected_blocks: None,
        }];
        while let Some(ScanFrame {
            reference,
            parent_generation,
            expected_level,
            expected_min,
            expected_blocks,
        }) = pending.pop()
        {
            if count == limit || ended {
                break;
            }
            let (actual, records) =
                self.disk_page_at(reference, kind, parent_generation, expected_level)?;
            if expected_min
                .as_ref()
                .is_some_and(|min| actual.minimum != *min)
                || expected_blocks.is_some_and(|blocks| actual.data_blocks != blocks)
            {
                return Err(Error::Corrupt("tree edge does not match its page"));
            }
            if root_edge.is_none() {
                root_edge = Some(actual.clone());
            }
            if actual.level == 0 {
                let first = records.partition_point(|key| fast_cmp(key, start).is_lt());
                for (key, value) in records.iter().skip(first) {
                    if past(key) {
                        ended = true;
                        break;
                    }
                    if last_key
                        .as_ref()
                        .is_some_and(|last| fast_cmp(last.as_ref(), key).is_ge())
                    {
                        return Err(Error::Corrupt("overlapping child key ranges"));
                    }
                    last_key = Some(Key::from(key));
                    count += 1;
                    if !visit(key, value)? || count == limit {
                        ended = true;
                        break;
                    }
                }
            } else {
                let first = records
                    .partition_point(|minimum| fast_cmp(minimum, start).is_le())
                    .saturating_sub(1);
                let last = records.partition_point(|minimum| !past(minimum));
                let wanted = first + 1 + (limit - count);
                for index in (first.min(last)..last.min(wanted)).rev() {
                    let (child_key, child_val) = records.record(index);
                    if child_key.is_empty() {
                        return Err(Error::Corrupt("child minimum or level mismatch"));
                    }
                    let child_ref = tree_ref(child_val)?;
                    if child_ref.generation > reference.generation {
                        return Err(Error::Corrupt("child generation exceeds parent"));
                    }
                    pending.push(ScanFrame {
                        reference: child_ref,
                        parent_generation: reference.generation,
                        expected_level: Some(actual.level - 1),
                        expected_min: Some(Key::from(child_key)),
                        expected_blocks: None,
                    });
                }
            }
        }
        match root_edge {
            Some(edge) => Ok(edge),
            None => self.root(root_ref, kind),
        }
    }

    /// Streaming version of `scan_before` that visits `(key, value)` slices
    /// directly in each borrowed leaf without allocating `Vec<Record>`.
    /// Returning `Ok(false)` from `visit` stops the scan early.
    pub fn scan_before_with(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let past = |key: &[u8]| end.is_some_and(|end| fast_cmp(key, end).is_ge());
        if limit > 64 {
            return Err(Error::LimitExceeded);
        }
        if self.cache.is_none()
            && let Link::Disk(root_ref) = root.link
        {
            let mut count = 0usize;
            let mut last_key: Option<Key> = None;
            let mut ended = false;
            let mut pending = vec![(
                root_ref,
                self.base.generation,
                Some(root.level),
                root.minimum.clone(),
                Some(root.data_blocks),
            )];
            while let Some((
                reference,
                parent_generation,
                expected_level,
                expected_min,
                expected_blocks,
            )) = pending.pop()
            {
                if count == limit || ended {
                    break;
                }
                let (actual, records) =
                    self.disk_page_at(reference, kind, parent_generation, expected_level)?;
                if actual.minimum != expected_min
                    || expected_blocks.is_some_and(|blocks| actual.data_blocks != blocks)
                {
                    return Err(Error::Corrupt("tree edge does not match its page"));
                }
                if actual.level == 0 {
                    let first = records.partition_point(|key| fast_cmp(key, start).is_lt());
                    for (key, value) in records.iter().skip(first) {
                        if past(key) {
                            ended = true;
                            break;
                        }
                        if last_key
                            .as_ref()
                            .is_some_and(|last| fast_cmp(last.as_ref(), key).is_ge())
                        {
                            return Err(Error::Corrupt("overlapping child key ranges"));
                        }
                        last_key = Some(Key::from(key));
                        count += 1;
                        if !visit(key, value)? || count == limit {
                            ended = true;
                            break;
                        }
                    }
                } else {
                    let first = records
                        .partition_point(|minimum| fast_cmp(minimum, start).is_le())
                        .saturating_sub(1);
                    let last = records.partition_point(|minimum| !past(minimum));
                    let wanted = first + 1 + (limit - count);
                    for index in (first.min(last)..last.min(wanted)).rev() {
                        let (child_key, child_val) = records.record(index);
                        if child_key.is_empty() {
                            return Err(Error::Corrupt("child minimum or level mismatch"));
                        }
                        let child_ref = tree_ref(child_val)?;
                        if child_ref.generation > reference.generation {
                            return Err(Error::Corrupt("child generation exceeds parent"));
                        }
                        pending.push((
                            child_ref,
                            reference.generation,
                            Some(actual.level - 1),
                            Key::from(child_key),
                            None,
                        ));
                    }
                }
            }
            return Ok(());
        }
        let mut count = 0usize;
        let mut last_key: Option<Key> = None;
        let mut pending = vec![root.clone()];
        let mut ended = false;
        while let Some(edge) = pending.pop() {
            if count == limit || ended {
                break;
            }
            let step = self.read_node(&edge, kind, |node| -> Result<()> {
                match &node.entries {
                    Entries::Leaf(records) => {
                        // A leaf's keys ascend, so skip to the first one at or
                        // past `start` instead of comparing each.
                        let first = records.partition_point(|key| fast_cmp(key, start).is_lt());
                        for (key, value) in records.iter().skip(first) {
                            if past(key) {
                                ended = true;
                                break;
                            }
                            if last_key
                                .as_ref()
                                .is_some_and(|last| fast_cmp(last.as_ref(), key).is_ge())
                            {
                                return Err(Error::Corrupt("overlapping child key ranges"));
                            }
                            last_key = Some(Key::from(key));
                            count += 1;
                            if !visit(key, value)? || count == limit {
                                ended = true;
                                break;
                            }
                        }
                        Ok(())
                    }
                    Entries::Branch(children) => {
                        let first = children
                            .partition_point_minimum(|minimum| fast_cmp(minimum, start).is_le())
                            .saturating_sub(1);
                        let last = children.partition_point_minimum(|minimum| !past(minimum));
                        // Each child after the first holds its minimum, a key past
                        // `start`, so one child per record still wanted is enough.
                        let wanted = first + 1 + (limit - count);
                        pending.extend(
                            (first.min(last)..last.min(wanted))
                                .rev()
                                .map(|index| children[index].clone()),
                        );
                        Ok(())
                    }
                }
            })?;
            step?;
        }
        Ok(())
    }

    pub fn split(
        &mut self,
        root: Edge,
        kind: TreeKind,
        key: &[u8],
    ) -> Result<(Option<Edge>, Option<Edge>)> {
        if root.minimum.as_ref() >= key {
            return Ok((None, Some(root)));
        }
        let node = self.load(&root, kind)?;
        match node.entries {
            Entries::Leaf(mut records) => {
                let at = records.partition_point(|candidate| candidate < key);
                if at == records.len() {
                    return Ok((Some(root), None));
                }
                let right = records.split_off(at)?;
                self.retire_root(&root);
                Ok((
                    Some(self.leaf(kind, records)?),
                    Some(self.leaf(kind, right)?),
                ))
            }
            Entries::Branch(children) => {
                let at = children.partition_point(|child| child.minimum.as_ref() < key) - 1;
                let mut children = children.into_vec();
                let right_children = children.split_off(at + 1);
                let boundary = children
                    .pop()
                    .ok_or(Error::Corrupt("missing split boundary"))?;
                let (left, right) = self.split(boundary, kind, key)?;
                self.retire_root(&root);
                let left_base = if children.is_empty() {
                    None
                } else {
                    Some(self.branch(kind, children)?)
                };
                let right_base = if right_children.is_empty() {
                    None
                } else {
                    Some(self.branch(kind, right_children)?)
                };
                Ok((
                    self.join(left_base, left, kind)?,
                    self.join(right, right_base, kind)?,
                ))
            }
        }
    }

    pub fn join(
        &mut self,
        left: Option<Edge>,
        right: Option<Edge>,
        kind: TreeKind,
    ) -> Result<Option<Edge>> {
        let (left, right) = match (left, right) {
            (None, right) => return Ok(right),
            (left, None) => return Ok(left),
            (Some(left), Some(right)) => (left, right),
        };
        if left.minimum >= right.minimum {
            return Err(Error::InvalidInput("join ranges are not ordered"));
        }
        let mut last = left.clone();
        loop {
            match self.load(&last, kind)?.entries {
                Entries::Leaf(records) => {
                    if records
                        .len()
                        .checked_sub(1)
                        .is_some_and(|last| records.key(last) >= right.minimum.as_ref())
                    {
                        return Err(Error::InvalidInput("join ranges overlap"));
                    }
                    break;
                }
                Entries::Branch(children) => {
                    last = children
                        .last()
                        .ok_or(Error::Corrupt("empty branch"))?
                        .clone()
                }
            }
        }
        let roots = self.join_nodes(left, right, kind)?;
        Ok(Some(if roots.len() == 1 {
            roots[0].clone()
        } else {
            self.branch(kind, roots)?
        }))
    }

    fn join_nodes(&mut self, left: Edge, right: Edge, kind: TreeKind) -> Result<Vec<Edge>> {
        if left.level == right.level {
            let a = self.load(&left, kind)?.entries;
            let b = self.load(&right, kind)?.entries;
            self.retire_root(&left);
            self.retire_root(&right);
            match (a, b) {
                (Entries::Leaf(mut a), Entries::Leaf(b)) => {
                    a.append(&b)?;
                    self.pack_leaves(kind, a, false)
                }
                (Entries::Branch(a), Entries::Branch(b)) => {
                    let mut a = a.into_vec();
                    a.extend(b.into_vec());
                    self.pack_branches(kind, a, false)
                }
                _ => Err(Error::Corrupt("equal tree levels have different kinds")),
            }
        } else if left.level > right.level {
            let Entries::Branch(children) = self.load(&left, kind)?.entries else {
                return Err(Error::Corrupt("nonzero level is a leaf"));
            };
            let mut children = children.into_vec();
            let boundary = children.pop().ok_or(Error::Corrupt("empty branch"))?;
            children.extend(self.join_nodes(boundary, right, kind)?);
            self.retire_root(&left);
            self.pack_branches(kind, children, false)
        } else {
            let Entries::Branch(children) = self.load(&right, kind)?.entries else {
                return Err(Error::Corrupt("nonzero level is a leaf"));
            };
            let mut children = children.into_vec();
            let boundary = children.remove(0);
            let mut joined = self.join_nodes(left, boundary, kind)?;
            joined.extend(children);
            self.retire_root(&right);
            self.pack_branches(kind, joined, false)
        }
    }

    /// Update draft branch `id` in place after replacing `children[index]` with
    /// `replacements`, avoiding branch/root cloning and heap allocations when
    /// the topology stays fixed.
    fn replace_child_in_place(
        &mut self,
        id: usize,
        kind: TreeKind,
        index: usize,
        replacements: Edges,
    ) -> Result<Edges> {
        let mut replacements = match replacements {
            Edges::Unchanged => return Ok(Edges::Unchanged),
            Edges::One(child) => {
                let node = &mut self.nodes[id];
                if let Entries::Branch(children) = &mut node.entries
                    && children.len() >= 2
                    && child.level + 1 == node.edge.level
                    && !child.minimum.is_empty()
                {
                    let old = &children[index];
                    let same_minimum = old.minimum.as_ref() == child.minimum.as_ref();
                    if same_minimum
                        && old.link == child.link
                        && old.data_blocks == child.data_blocks
                        && old.level == child.level
                    {
                        return Ok(Edges::Unchanged);
                    }
                    let old_data_blocks = old.data_blocks;
                    let fits_and_ordered = if same_minimum {
                        true
                    } else {
                        let grown = child.minimum.len().saturating_sub(old.minimum.len());
                        let fits = grown == 0
                            || children.iter().map(|c| 20 + c.minimum.len()).sum::<usize>() + grown
                                <= PAYLOAD;
                        fits && index.checked_sub(1).is_none_or(|previous| {
                            fast_cmp(&children[previous].minimum, &child.minimum).is_lt()
                        }) && children
                            .get(index + 1)
                            .is_none_or(|next| fast_cmp(&child.minimum, &next.minimum).is_lt())
                    };
                    if fits_and_ordered {
                        let total = node
                            .edge
                            .data_blocks
                            .checked_sub(old_data_blocks)
                            .and_then(|total| total.checked_add(child.data_blocks))
                            .filter(|total| *total <= self.base.blocks)
                            .ok_or(Error::Corrupt("subtree total exceeds volume"))?;
                        let min_changed = index == 0 && !same_minimum;
                        let blocks_changed = total != node.edge.data_blocks;
                        if id < self.owned {
                            self.undo_log.push(NodeUndo::BranchSet {
                                id,
                                child_index: index,
                                old_child: children[index].clone(),
                                old_minimums_clean: children.minimums_clean,
                                old_edge_minimum: min_changed.then(|| node.edge.minimum.clone()),
                                old_edge_data_blocks: node.edge.data_blocks,
                            });
                        }
                        if min_changed {
                            node.edge.minimum = child.minimum.clone();
                        }
                        node.edge.data_blocks = total;
                        children.set(index, child, same_minimum);
                        return Ok(if min_changed || blocks_changed {
                            Edges::One(node.edge.clone())
                        } else {
                            Edges::Unchanged
                        });
                    }
                }
                vec![child]
            }
            Edges::Many(vec) => vec,
        };
        // Slow path (child split or key grew past page capacity): leave pre-mark
        // draft `id` untouched so `rewind` stays exact, and pack fresh branches.
        let root_edge = self.nodes[id].edge.clone();
        let node = self.take(&root_edge, kind)?;
        let Entries::Branch(children) = node.entries else {
            return Err(Error::Corrupt("nonzero level is a leaf"));
        };
        let append = index + 1 == children.len();
        let mut children = children.into_vec();
        children.splice(index..index + 1, replacements.drain(..));
        Ok(Edges::Many(self.pack_branches(kind, children, append)?))
    }

    /// Direct O(1) in-place leaf put via `draft_fingers` when the key belongs
    /// to a cached draft leaf, won't change its minimum or data_blocks total,
    /// and fits without splitting.
    fn try_put_at_draft_finger(
        &mut self,
        root_id: usize,
        kind: TreeKind,
        key: &[u8],
        value: &[u8],
    ) -> Result<bool> {
        let epoch = self.structure_epoch;
        let mut target = None;
        for finger in self.draft_fingers.into_iter().flatten() {
            if finger.root_id != root_id || finger.kind != kind || finger.epoch != epoch {
                continue;
            }
            let Some(node) = self.nodes.get(finger.leaf_id) else {
                continue;
            };
            if node.kind != kind || node.taken() {
                continue;
            }
            if let Entries::Leaf(records) = &node.entries
                && records.dead <= BLOCK_BYTES
                && let Some(last) = records.len().checked_sub(1)
                && fast_cmp(key, records.key(0)).is_ge()
                && (finger.rightmost || fast_cmp(key, records.key(last)).is_le())
            {
                target = Some(finger.leaf_id);
                break;
            }
        }
        let Some(id) = target else {
            return Ok(false);
        };
        let new = leaf_record_blocks(kind, key, value, self.base.blocks, self.generation)?;
        let base_blocks = self.base.blocks;
        let generation = self.generation;
        let save = id < self.owned;
        let node = &mut self.nodes[id];
        let Entries::Leaf(records) = &mut node.entries else {
            return Ok(false);
        };
        let last = records.len() - 1;
        let found = match fast_cmp(records.key(last), key) {
            std::cmp::Ordering::Less => Err(last + 1),
            std::cmp::Ordering::Equal => Ok(last),
            std::cmp::Ordering::Greater => records.search(key),
        };
        let predicted_payload = match found {
            Ok(index) => records.payload() - usize::from(records.spans[index].value) + value.len(),
            Err(_) => records.payload() + 4 + key.len() + value.len(),
        };
        if predicted_payload > PAYLOAD {
            return Ok(false);
        }
        match found {
            Ok(index) => {
                let (old_key, old_value) = records.record(index);
                let old = if kind == TreeKind::Catalog && old_key.get(8) == Some(&3) {
                    leaf_record_blocks(kind, old_key, old_value, base_blocks, generation)?
                } else {
                    0
                };
                if old != new {
                    return Ok(false);
                }
                let (old_span, old_val, old_bytes_len, old_dead) =
                    records.replace_value_undoable(index, value, save)?;
                if save {
                    self.undo_log.push(NodeUndo::LeafReplace {
                        id,
                        index,
                        old_span,
                        old_value: old_val,
                        old_bytes_len,
                        old_dead,
                        old_data_blocks: node.edge.data_blocks,
                    });
                }
                Ok(true)
            }
            Err(index) => {
                if index == 0 || new != 0 {
                    return Ok(false);
                }
                let old_bytes_len = records.bytes.len();
                if index == records.len() {
                    records.push(key, value)?;
                } else {
                    records.insert(index, key, value)?;
                }
                if save {
                    self.undo_log.push(NodeUndo::LeafInsert {
                        id,
                        index,
                        old_bytes_len,
                        old_minimum: None,
                        old_data_blocks: node.edge.data_blocks,
                    });
                }
                Ok(true)
            }
        }
    }

    /// Direct O(1) in-place leaf remove via `draft_fingers` when the key lies
    /// strictly inside a cached draft leaf (keeping index 0 and >1 records)
    /// and carries zero data blocks.
    fn try_remove_at_draft_finger(
        &mut self,
        root_id: usize,
        kind: TreeKind,
        key: &[u8],
    ) -> Result<bool> {
        let epoch = self.structure_epoch;
        let mut target = None;
        for finger in self.draft_fingers.into_iter().flatten() {
            if finger.root_id != root_id || finger.kind != kind || finger.epoch != epoch {
                continue;
            }
            let Some(node) = self.nodes.get(finger.leaf_id) else {
                continue;
            };
            if node.kind != kind || node.taken() {
                continue;
            }
            if let Entries::Leaf(records) = &node.entries
                && records.len() > 1
                && fast_cmp(key, records.key(0)).is_gt()
                && (finger.rightmost || fast_cmp(key, records.key(records.len() - 1)).is_le())
            {
                target = Some(finger.leaf_id);
                break;
            }
        }
        let Some(id) = target else {
            return Ok(false);
        };
        let base_blocks = self.base.blocks;
        let generation = self.generation;
        let save = id < self.owned;
        let node = &mut self.nodes[id];
        let Entries::Leaf(records) = &mut node.entries else {
            return Ok(false);
        };
        let Ok(index) = records.search(key) else {
            // Key is guaranteed absent from the whole tree.
            return Ok(true);
        };
        let (old_key, old_value) = records.record(index);
        let old_blocks = if kind == TreeKind::Catalog && old_key.get(8) == Some(&3) {
            leaf_record_blocks(kind, old_key, old_value, base_blocks, generation)?
        } else {
            0
        };
        if old_blocks != 0 {
            return Ok(false);
        }
        let removed_span = records.spans[index];
        let old_dead = records.dead;
        records.remove(index);
        if save {
            self.undo_log.push(NodeUndo::LeafRemove {
                id,
                index,
                removed: vec![removed_span],
                old_dead,
                old_minimum: None,
                old_data_blocks: node.edge.data_blocks,
            });
        }
        Ok(true)
    }

    // Copy the affected path, or mutate existing drafts in place when `in_place`
    // undo logging is active. Fixed-width replacement preserves topology.
    fn put_nodes(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        key: &[u8],
        value: &[u8],
        root_draft: Option<usize>,
        rightmost: bool,
    ) -> Result<Edges> {
        if self.in_place
            && let Link::Draft(id) = root.link
        {
            return self.put_draft(id, kind, key, value, root_draft, rightmost);
        }
        let node = self.take(root, kind)?;
        let replacements = match node.entries {
            Entries::Leaf(mut records) => {
                // The other records were checked when their page was decoded
                // or when they entered a draft, and `seal` checks every page
                // it encodes, so only the new record needs checking here.
                let mut total = node.edge.data_blocks;
                let new = leaf_record_blocks(kind, key, value, self.base.blocks, self.generation)?;
                let (appended, found) = match records.len().checked_sub(1) {
                    None => (true, Err(0)),
                    Some(last) => match fast_cmp(records.key(last), key) {
                        std::cmp::Ordering::Less => (true, Err(last + 1)),
                        std::cmp::Ordering::Equal => (false, Ok(last)),
                        std::cmp::Ordering::Greater => (false, records.search(key)),
                    },
                };
                match found {
                    Ok(index) => {
                        // Only catalog extent records carry data blocks.
                        let (old_key, old_value) = records.record(index);
                        let old = if kind == TreeKind::Catalog && old_key.get(8) == Some(&3) {
                            leaf_record_blocks(
                                kind,
                                old_key,
                                old_value,
                                self.base.blocks,
                                self.generation,
                            )?
                        } else {
                            0
                        };
                        total = total
                            .checked_sub(old)
                            .ok_or(Error::Corrupt("leaf data-block total underflow"))?;
                        records.replace_value(index, value)?;
                    }
                    Err(index) => {
                        if index == records.len() {
                            records.push(key, value)?;
                        } else {
                            records.insert(index, key, value)?;
                        }
                    }
                }
                total = total
                    .checked_add(new)
                    .filter(|total| *total <= self.base.blocks)
                    .ok_or(Error::InvalidInput(
                        "leaf data-block total exceeds geometry",
                    ))?;
                if records.payload() <= PAYLOAD {
                    let minimum = records.minimum(Some(&node.edge.minimum));
                    Edges::One(self.draft(kind, Entries::Leaf(records), minimum, 0, total)?)
                } else {
                    Edges::Many(self.pack_leaves(kind, records, appended)?)
                }
            }
            Entries::Branch(children) => {
                let index = children
                    .partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le())
                    .saturating_sub(1);
                let child_rightmost = rightmost && index + 1 == children.len();
                let replacements = self.put_nodes(
                    &children[index],
                    kind,
                    key,
                    value,
                    root_draft,
                    child_rightmost,
                )?;
                self.replace_child(kind, &node.edge, children, index, replacements)?
            }
        };
        self.retire_root(root);
        Ok(replacements)
    }

    /// In-place draft descent for `put_nodes` without cloning branch edges.
    fn put_draft(
        &mut self,
        id: usize,
        kind: TreeKind,
        key: &[u8],
        value: &[u8],
        root_draft: Option<usize>,
        rightmost: bool,
    ) -> Result<Edges> {
        let valid = self
            .nodes
            .get(id)
            .is_some_and(|node| node.kind == kind && !node.taken());
        if !valid {
            return Err(Error::InvalidInput("unknown draft tree node"));
        }
        let is_leaf = matches!(self.nodes[id].entries, Entries::Leaf(_));
        if is_leaf {
            let new = leaf_record_blocks(kind, key, value, self.base.blocks, self.generation)?;
            let save = id < self.owned;
            // Bound dead bytes accumulated from variable-length replacements.
            let needs_compact = matches!(
                &self.nodes[id].entries,
                Entries::Leaf(records) if records.dead > BLOCK_BYTES
            );
            if needs_compact && let Entries::Leaf(records) = &mut self.nodes[id].entries {
                let compacted = records.clone();
                let old_leaf = std::mem::replace(records, compacted);
                if save {
                    self.undo_log.push(NodeUndo::RestoreNode {
                        id,
                        node: Node {
                            kind: self.nodes[id].kind,
                            entries: Entries::Leaf(old_leaf),
                            edge: self.nodes[id].edge.clone(),
                        },
                    });
                }
            }
            let can_in_place = {
                let node = &self.nodes[id];
                let Entries::Leaf(records) = &node.entries else {
                    unreachable!();
                };
                let found = match records.len().checked_sub(1) {
                    None => Err(0),
                    Some(last) => match fast_cmp(records.key(last), key) {
                        std::cmp::Ordering::Less => Err(last + 1),
                        std::cmp::Ordering::Equal => Ok(last),
                        std::cmp::Ordering::Greater => records.search(key),
                    },
                };
                let predicted_payload = match found {
                    Ok(index) => {
                        records.payload() - usize::from(records.spans[index].value) + value.len()
                    }
                    Err(_) => records.payload() + 4 + key.len() + value.len(),
                };
                (predicted_payload <= PAYLOAD).then_some(found)
            };
            if let Some(found) = can_in_place {
                let base_blocks = self.base.blocks;
                let generation = self.generation;
                let node = &mut self.nodes[id];
                let Entries::Leaf(records) = &mut node.entries else {
                    unreachable!();
                };
                let old_blocks_total = node.edge.data_blocks;
                let mut total = old_blocks_total;
                let mut min_changed = false;
                match found {
                    Ok(index) => {
                        let (old_key, old_value) = records.record(index);
                        let old = if kind == TreeKind::Catalog && old_key.get(8) == Some(&3) {
                            leaf_record_blocks(kind, old_key, old_value, base_blocks, generation)?
                        } else {
                            0
                        };
                        total = total
                            .checked_sub(old)
                            .and_then(|t| t.checked_add(new))
                            .filter(|t| *t <= base_blocks)
                            .ok_or(Error::InvalidInput(
                                "leaf data-block total exceeds geometry",
                            ))?;
                        let (old_span, old_val, old_bytes_len, old_dead) =
                            records.replace_value_undoable(index, value, save)?;
                        if save {
                            self.undo_log.push(NodeUndo::LeafReplace {
                                id,
                                index,
                                old_span,
                                old_value: old_val,
                                old_bytes_len,
                                old_dead,
                                old_data_blocks: old_blocks_total,
                            });
                        }
                        node.edge.data_blocks = total;
                    }
                    Err(index) => {
                        total = total.checked_add(new).filter(|t| *t <= base_blocks).ok_or(
                            Error::InvalidInput("leaf data-block total exceeds geometry"),
                        )?;
                        let old_bytes_len = records.bytes.len();
                        if index == records.len() {
                            records.push(key, value)?;
                        } else {
                            records.insert(index, key, value)?;
                        }
                        let old_min = if index == 0 {
                            min_changed = true;
                            let prev = node.edge.minimum.clone();
                            node.edge.minimum = Key::from(key);
                            Some(prev)
                        } else {
                            None
                        };
                        if save {
                            self.undo_log.push(NodeUndo::LeafInsert {
                                id,
                                index,
                                old_bytes_len,
                                old_minimum: old_min,
                                old_data_blocks: old_blocks_total,
                            });
                        }
                        node.edge.data_blocks = total;
                    }
                }
                let result = if min_changed || total != old_blocks_total {
                    Edges::One(node.edge.clone())
                } else {
                    Edges::Unchanged
                };
                if let Some(root_id) = root_draft {
                    self.remember_draft_finger(root_id, kind, id, rightmost);
                }
                return Ok(result);
            }
            // Split path: fall back to copy/pack without mutating pre-mark draft `id`.
            let edge = self.nodes[id].edge.clone();
            let node = self.take(&edge, kind)?;
            let Entries::Leaf(mut records) = node.entries else {
                unreachable!();
            };
            let mut total = node.edge.data_blocks;
            let (appended, found) = match records.len().checked_sub(1) {
                None => (true, Err(0)),
                Some(last) => match fast_cmp(records.key(last), key) {
                    std::cmp::Ordering::Less => (true, Err(last + 1)),
                    std::cmp::Ordering::Equal => (false, Ok(last)),
                    std::cmp::Ordering::Greater => (false, records.search(key)),
                },
            };
            match found {
                Ok(index) => {
                    let (old_key, old_value) = records.record(index);
                    let old = if kind == TreeKind::Catalog && old_key.get(8) == Some(&3) {
                        leaf_record_blocks(
                            kind,
                            old_key,
                            old_value,
                            self.base.blocks,
                            self.generation,
                        )?
                    } else {
                        0
                    };
                    total = total
                        .checked_sub(old)
                        .ok_or(Error::Corrupt("leaf data-block total underflow"))?;
                    records.replace_value(index, value)?;
                }
                Err(index) => {
                    if index == records.len() {
                        records.push(key, value)?;
                    } else {
                        records.insert(index, key, value)?;
                    }
                }
            }
            total = total
                .checked_add(new)
                .filter(|total| *total <= self.base.blocks)
                .ok_or(Error::InvalidInput(
                    "leaf data-block total exceeds geometry",
                ))?;
            return Ok(if records.payload() <= PAYLOAD {
                let minimum = records.minimum(Some(&node.edge.minimum));
                Edges::One(self.draft(kind, Entries::Leaf(records), minimum, 0, total)?)
            } else {
                Edges::Many(self.pack_leaves(kind, records, appended)?)
            });
        }
        let (index, child_rightmost, child_link) = {
            let Entries::Branch(children) = &self.nodes[id].entries else {
                unreachable!();
            };
            let index = children
                .partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le())
                .saturating_sub(1);
            (
                index,
                rightmost && index + 1 == children.len(),
                children[index].link,
            )
        };
        let replacements = match child_link {
            Link::Draft(child_id) => {
                self.put_draft(child_id, kind, key, value, root_draft, child_rightmost)?
            }
            Link::Disk(_) => {
                let child_edge = {
                    let Entries::Branch(children) = &self.nodes[id].entries else {
                        unreachable!();
                    };
                    children[index].clone()
                };
                self.put_nodes(&child_edge, kind, key, value, root_draft, child_rightmost)?
            }
        };
        self.replace_child_in_place(id, kind, index, replacements)
    }

    /// A branch with `children[index]` replaced by `replacements`. One child
    /// replaced in a branch that still fits its page needs only the new
    /// child's level, order and total checked; anything else is repacked
    /// and fully checked.
    fn replace_child(
        &mut self,
        kind: TreeKind,
        edge: &Edge,
        mut children: Branch,
        index: usize,
        replacements: Edges,
    ) -> Result<Edges> {
        let replacements = match replacements {
            Edges::Unchanged => {
                return Ok(Edges::One(self.draft(
                    kind,
                    Entries::Branch(children),
                    edge.minimum.clone(),
                    edge.level,
                    edge.data_blocks,
                )?));
            }
            Edges::One(child) => {
                if children.len() >= 2 && child.level + 1 == edge.level && !child.minimum.is_empty()
                {
                    let old = &children[index];
                    let old_data_blocks = old.data_blocks;
                    let same_minimum = old.minimum.as_ref() == child.minimum.as_ref();
                    let fits_and_ordered = if same_minimum {
                        true
                    } else {
                        let grown = child.minimum.len().saturating_sub(old.minimum.len());
                        let fits = grown == 0
                            || children.iter().map(|c| 20 + c.minimum.len()).sum::<usize>() + grown
                                <= PAYLOAD;
                        fits && index.checked_sub(1).is_none_or(|previous| {
                            fast_cmp(&children[previous].minimum, &child.minimum).is_lt()
                        }) && children
                            .get(index + 1)
                            .is_none_or(|next| fast_cmp(&child.minimum, &next.minimum).is_lt())
                    };
                    if fits_and_ordered {
                        let total = edge
                            .data_blocks
                            .checked_sub(old_data_blocks)
                            .and_then(|total| total.checked_add(child.data_blocks))
                            .filter(|total| *total <= self.base.blocks)
                            .ok_or(Error::Corrupt("subtree total exceeds volume"))?;
                        let minimum = if index == 0 && !same_minimum {
                            child.minimum.clone()
                        } else {
                            edge.minimum.clone()
                        };
                        children.set(index, child, same_minimum);
                        return Ok(Edges::One(self.draft(
                            kind,
                            Entries::Branch(children),
                            minimum,
                            edge.level,
                            total,
                        )?));
                    }
                }
                vec![child]
            }
            Edges::Many(vec) => vec,
        };
        // A split of the last child is an append at this branch's end too.
        let append = index + 1 == children.len();
        let mut children = children.into_vec();
        children.splice(index..index + 1, replacements);
        Ok(Edges::Many(self.pack_branches(kind, children, append)?))
    }

    /// A leaf-parent branch without `children[index]`, a leaf whose last
    /// records are going. The branch keeps at least two children, so every
    /// leaf stays at the same depth; with fewer the caller rebuilds the
    /// interval instead. That rebuild is a split and a join of the whole
    /// tree; taking it for every emptied leaf was 71% of a small-file removal.
    fn drop_leaf(
        &mut self,
        kind: TreeKind,
        edge: &Edge,
        children: Branch,
        index: usize,
    ) -> Result<Edge> {
        let mut children = children.into_vec();
        let child = children.remove(index);
        self.retire_root(&child);
        let total = edge
            .data_blocks
            .checked_sub(child.data_blocks)
            .ok_or(Error::Corrupt("subtree total underflow"))?;
        let minimum = children[0].minimum.clone();
        self.draft(kind, Entries::Branch(children.into()), minimum, 1, total)
    }

    /// Data blocks a leaf record accounts for; only catalog extents have any.
    fn record_blocks(&self, kind: TreeKind, key: &[u8], value: &[u8]) -> Result<u64> {
        if kind == TreeKind::Catalog && key.get(8) == Some(&3) {
            leaf_record_blocks(kind, key, value, self.base.blocks, self.generation)
        } else {
            Ok(0)
        }
    }

    /// Insert or replace a record. Drafts made since the last mark, or since
    /// the forest was created if there is none, are moved out instead of
    /// copied. A failed put can leave `root` unreadable, so after an error
    /// rewind to an earlier mark or drop the forest.
    pub fn put(&mut self, root: Edge, kind: TreeKind, key: &[u8], value: &[u8]) -> Result<Edge> {
        if key.len() > 1024 || value.len() > 3072 {
            return Err(Error::InvalidInput("oversized record"));
        }
        let root_draft = match root.link {
            Link::Draft(id) => {
                if self.in_place && self.try_put_at_draft_finger(id, kind, key, value)? {
                    return Ok(root);
                }
                Some(id)
            }
            Link::Disk(_) => None,
        };
        match self.put_nodes(&root, kind, key, value, root_draft, true)? {
            Edges::Unchanged => Ok(root),
            Edges::One(edge) => Ok(edge),
            Edges::Many(mut roots) if roots.len() == 1 => roots
                .pop()
                .ok_or(Error::InvalidInput("insert produced empty tree")),
            Edges::Many(roots) => self.branch(kind, roots),
        }
    }

    // Copy the affected path, as `put_nodes` does. Emptying the leaf would
    // remove nodes, which can leave a branch with a single child that
    // `Forest::branch` collapses, making leaf depths uneven. Nothing is
    // retired or drafted before the recursion returns, so those removals
    // report back and the caller rebuilds by interval instead.
    fn remove_nodes(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        key: &[u8],
        root_draft: Option<usize>,
        rightmost: bool,
    ) -> Result<Removal> {
        if self.in_place
            && let Link::Draft(id) = root.link
        {
            return self.remove_draft(id, kind, key, root_draft, rightmost);
        }
        let node = self.take(root, kind)?;
        let replacements = match node.entries {
            Entries::Leaf(mut records) => {
                let Ok(index) = records.search(key) else {
                    self.restore(
                        root,
                        Node {
                            kind: node.kind,
                            entries: Entries::Leaf(records),
                            edge: node.edge,
                        },
                    );
                    return Ok(Removal::Absent);
                };
                if records.len() == 1 {
                    self.restore(
                        root,
                        Node {
                            kind: node.kind,
                            entries: Entries::Leaf(records),
                            edge: node.edge,
                        },
                    );
                    return Ok(Removal::EmptiesLeaf);
                }
                // The others were checked when they entered this leaf.
                let (old_key, old_value) = records.record(index);
                let total = node
                    .edge
                    .data_blocks
                    .checked_sub(self.record_blocks(kind, old_key, old_value)?)
                    .ok_or(Error::Corrupt("leaf data-block total underflow"))?;
                records.remove(index);
                let minimum = records.minimum(Some(&node.edge.minimum));
                Edges::One(self.draft(kind, Entries::Leaf(records), minimum, 0, total)?)
            }
            Entries::Branch(children) => {
                let index = children
                    .partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le())
                    .saturating_sub(1);
                let child_rightmost = rightmost && index + 1 == children.len();
                match self.remove_nodes(&children[index], kind, key, root_draft, child_rightmost)? {
                    Removal::Replaced(replacements) => {
                        self.replace_child(kind, &node.edge, children, index, replacements)?
                    }
                    Removal::EmptiesLeaf if node.edge.level == 1 && children.len() > 2 => {
                        Edges::One(self.drop_leaf(kind, &node.edge, children, index)?)
                    }
                    other => {
                        self.restore(
                            root,
                            Node {
                                kind: node.kind,
                                entries: Entries::Branch(children),
                                edge: node.edge,
                            },
                        );
                        return Ok(other);
                    }
                }
            }
        };
        self.retire_root(root);
        Ok(Removal::Replaced(replacements))
    }

    fn remove_draft(
        &mut self,
        id: usize,
        kind: TreeKind,
        key: &[u8],
        root_draft: Option<usize>,
        rightmost: bool,
    ) -> Result<Removal> {
        let valid = self
            .nodes
            .get(id)
            .is_some_and(|node| node.kind == kind && !node.taken());
        if !valid {
            return Err(Error::InvalidInput("unknown draft tree node"));
        }
        let is_leaf = matches!(self.nodes[id].entries, Entries::Leaf(_));
        if is_leaf {
            let save = id < self.owned;
            let base_blocks = self.base.blocks;
            let generation = self.generation;
            let node = &mut self.nodes[id];
            let Entries::Leaf(records) = &mut node.entries else {
                unreachable!();
            };
            let Ok(index) = records.search(key) else {
                if let Some(root_id) = root_draft {
                    self.remember_draft_finger(root_id, kind, id, rightmost);
                }
                return Ok(Removal::Absent);
            };
            if records.len() == 1 {
                return Ok(Removal::EmptiesLeaf);
            }
            let (old_key, old_value) = records.record(index);
            let old_blocks = if kind == TreeKind::Catalog && old_key.get(8) == Some(&3) {
                leaf_record_blocks(kind, old_key, old_value, base_blocks, generation)?
            } else {
                0
            };
            let old_blocks_total = node.edge.data_blocks;
            let total = old_blocks_total
                .checked_sub(old_blocks)
                .ok_or(Error::Corrupt("leaf data-block total underflow"))?;
            let removed_span = records.spans[index];
            let old_dead = records.dead;
            records.remove(index);
            let min_changed = index == 0;
            let old_min = if min_changed {
                let prev = node.edge.minimum.clone();
                node.edge.minimum = records.minimum(Some(&prev));
                Some(prev)
            } else {
                None
            };
            if save {
                self.undo_log.push(NodeUndo::LeafRemove {
                    id,
                    index,
                    removed: vec![removed_span],
                    old_dead,
                    old_minimum: old_min,
                    old_data_blocks: old_blocks_total,
                });
            }
            node.edge.data_blocks = total;
            let result = if min_changed || total != old_blocks_total {
                Edges::One(node.edge.clone())
            } else {
                Edges::Unchanged
            };
            if let Some(root_id) = root_draft {
                self.remember_draft_finger(root_id, kind, id, rightmost);
            }
            return Ok(Removal::Replaced(result));
        }
        let (index, child_rightmost, child_link, level, len) = {
            let node = &self.nodes[id];
            let Entries::Branch(children) = &node.entries else {
                unreachable!();
            };
            let index = children
                .partition_point_minimum(|minimum| fast_cmp(minimum, key).is_le())
                .saturating_sub(1);
            (
                index,
                rightmost && index + 1 == children.len(),
                children[index].link,
                node.edge.level,
                children.len(),
            )
        };
        let step = match child_link {
            Link::Draft(child_id) => {
                self.remove_draft(child_id, kind, key, root_draft, child_rightmost)?
            }
            Link::Disk(_) => {
                let child_edge = {
                    let Entries::Branch(children) = &self.nodes[id].entries else {
                        unreachable!();
                    };
                    children[index].clone()
                };
                self.remove_nodes(&child_edge, kind, key, root_draft, child_rightmost)?
            }
        };
        match step {
            Removal::Replaced(replacements) => Ok(Removal::Replaced(self.replace_child_in_place(
                id,
                kind,
                index,
                replacements,
            )?)),
            Removal::EmptiesLeaf if level == 1 && len > 2 => {
                let root_edge = self.nodes[id].edge.clone();
                let node = self.take(&root_edge, kind)?;
                let Entries::Branch(children) = node.entries else {
                    unreachable!();
                };
                Ok(Removal::Replaced(Edges::One(
                    self.drop_leaf(kind, &node.edge, children, index)?,
                )))
            }
            other => Ok(other),
        }
    }

    /// Inspect and remove every record in `[low, high)` in a single descent
    /// when all matching records reside in one leaf and `accept` approves them.
    pub fn remove_run_if(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        low: &[u8],
        high: &[u8],
        mut accept: impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<RunOutcome> {
        match self.run_nodes_if(root, kind, low, high, &mut accept)? {
            RunStep::Fallback | RunStep::EmptiesLeaf => Ok(RunOutcome::Fallback),
            RunStep::Rejected => Ok(RunOutcome::Rejected),
            RunStep::Replaced(Edges::Unchanged) => Ok(RunOutcome::Removed(root.clone())),
            RunStep::Replaced(Edges::One(edge)) => Ok(RunOutcome::Removed(edge)),
            RunStep::Replaced(Edges::Many(mut roots)) if roots.len() == 1 => Ok(
                RunOutcome::Removed(roots.pop().ok_or(Error::Corrupt("empty run replacement"))?),
            ),
            RunStep::Replaced(Edges::Many(roots)) => {
                Ok(RunOutcome::Removed(self.branch(kind, roots)?))
            }
        }
    }

    fn run_nodes_if(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        low: &[u8],
        high: &[u8],
        accept: &mut impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<RunStep> {
        if self.in_place
            && let Link::Draft(id) = root.link
        {
            return self.run_draft_if(id, kind, low, high, accept);
        }
        let node = self.take(root, kind)?;
        let replacements = match node.entries {
            Entries::Leaf(mut records) => {
                let first = records.partition_point(|key| fast_cmp(key, low).is_lt());
                let last = records.partition_point(|key| fast_cmp(key, high).is_lt());
                if first == last {
                    self.restore(
                        root,
                        Node {
                            kind: node.kind,
                            entries: Entries::Leaf(records),
                            edge: node.edge,
                        },
                    );
                    return Ok(RunStep::Fallback);
                }
                for index in first..last {
                    let (key, value) = records.record(index);
                    if !accept(key, value)? {
                        self.restore(
                            root,
                            Node {
                                kind: node.kind,
                                entries: Entries::Leaf(records),
                                edge: node.edge,
                            },
                        );
                        return Ok(RunStep::Rejected);
                    }
                }
                if last - first == records.len() {
                    self.restore(
                        root,
                        Node {
                            kind: node.kind,
                            entries: Entries::Leaf(records),
                            edge: node.edge,
                        },
                    );
                    return Ok(RunStep::EmptiesLeaf);
                }
                let mut total = node.edge.data_blocks;
                for index in first..last {
                    let (key, value) = records.record(index);
                    total = total
                        .checked_sub(self.record_blocks(kind, key, value)?)
                        .ok_or(Error::Corrupt("leaf data-block total underflow"))?;
                }
                records.remove_range(first..last);
                let minimum = records.minimum(Some(&node.edge.minimum));
                Edges::One(self.draft(kind, Entries::Leaf(records), minimum, 0, total)?)
            }
            Entries::Branch(children) => {
                let index = children
                    .partition_point_minimum(|minimum| fast_cmp(minimum, low).is_le())
                    .saturating_sub(1);
                if children
                    .get(index + 1)
                    .is_some_and(|next| fast_cmp(next.minimum.as_ref(), high).is_lt())
                {
                    self.restore(
                        root,
                        Node {
                            kind: node.kind,
                            entries: Entries::Branch(children),
                            edge: node.edge,
                        },
                    );
                    return Ok(RunStep::Fallback);
                }
                match self.run_nodes_if(&children[index], kind, low, high, accept)? {
                    RunStep::Fallback => {
                        self.restore(
                            root,
                            Node {
                                kind: node.kind,
                                entries: Entries::Branch(children),
                                edge: node.edge,
                            },
                        );
                        return Ok(RunStep::Fallback);
                    }
                    RunStep::Rejected => {
                        self.restore(
                            root,
                            Node {
                                kind: node.kind,
                                entries: Entries::Branch(children),
                                edge: node.edge,
                            },
                        );
                        return Ok(RunStep::Rejected);
                    }
                    RunStep::EmptiesLeaf => {
                        if node.edge.level != 1 || children.len() <= 2 {
                            self.restore(
                                root,
                                Node {
                                    kind: node.kind,
                                    entries: Entries::Branch(children),
                                    edge: node.edge,
                                },
                            );
                            return Ok(RunStep::Fallback);
                        }
                        Edges::One(self.drop_leaf(kind, &node.edge, children, index)?)
                    }
                    RunStep::Replaced(replacements) => {
                        self.replace_child(kind, &node.edge, children, index, replacements)?
                    }
                }
            }
        };
        self.retire_root(root);
        Ok(RunStep::Replaced(replacements))
    }

    fn run_draft_if(
        &mut self,
        id: usize,
        kind: TreeKind,
        low: &[u8],
        high: &[u8],
        accept: &mut impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<RunStep> {
        let valid = self
            .nodes
            .get(id)
            .is_some_and(|node| node.kind == kind && !node.taken());
        if !valid {
            return Err(Error::InvalidInput("unknown draft tree node"));
        }
        let is_leaf = matches!(self.nodes[id].entries, Entries::Leaf(_));
        if is_leaf {
            let save = id < self.owned;
            let base_blocks = self.base.blocks;
            let generation = self.generation;
            let node = &mut self.nodes[id];
            let Entries::Leaf(records) = &mut node.entries else {
                unreachable!();
            };
            let first = records.partition_point(|key| fast_cmp(key, low).is_lt());
            let last = records.partition_point(|key| fast_cmp(key, high).is_lt());
            if first == last {
                return Ok(RunStep::Fallback);
            }
            for index in first..last {
                let (key, value) = records.record(index);
                if !accept(key, value)? {
                    return Ok(RunStep::Rejected);
                }
            }
            if last - first == records.len() {
                return Ok(RunStep::EmptiesLeaf);
            }
            let old_blocks_total = node.edge.data_blocks;
            let mut total = old_blocks_total;
            for index in first..last {
                let (key, value) = records.record(index);
                let blocks = if kind == TreeKind::Catalog && key.get(8) == Some(&3) {
                    leaf_record_blocks(kind, key, value, base_blocks, generation)?
                } else {
                    0
                };
                total = total
                    .checked_sub(blocks)
                    .ok_or(Error::Corrupt("leaf data-block total underflow"))?;
            }
            let removed = if save {
                records.spans[first..last].to_vec()
            } else {
                Vec::new()
            };
            let old_dead = records.dead;
            records.remove_range(first..last);
            let min_changed = first == 0;
            let old_min = if min_changed {
                let prev = node.edge.minimum.clone();
                node.edge.minimum = records.minimum(Some(&prev));
                Some(prev)
            } else {
                None
            };
            if save {
                self.undo_log.push(NodeUndo::LeafRemove {
                    id,
                    index: first,
                    removed,
                    old_dead,
                    old_minimum: old_min,
                    old_data_blocks: old_blocks_total,
                });
            }
            node.edge.data_blocks = total;
            return Ok(RunStep::Replaced(
                if min_changed || total != old_blocks_total {
                    Edges::One(node.edge.clone())
                } else {
                    Edges::Unchanged
                },
            ));
        }
        let (index, child_link, spans_next, level, len) = {
            let node = &self.nodes[id];
            let Entries::Branch(children) = &node.entries else {
                unreachable!();
            };
            let index = children
                .partition_point_minimum(|minimum| fast_cmp(minimum, low).is_le())
                .saturating_sub(1);
            let spans_next = children
                .get(index + 1)
                .is_some_and(|next| fast_cmp(next.minimum.as_ref(), high).is_lt());
            (
                index,
                children[index].link,
                spans_next,
                node.edge.level,
                children.len(),
            )
        };
        if spans_next {
            return Ok(RunStep::Fallback);
        }
        let step = match child_link {
            Link::Draft(child_id) => self.run_draft_if(child_id, kind, low, high, accept)?,
            Link::Disk(_) => {
                let child_edge = {
                    let Entries::Branch(children) = &self.nodes[id].entries else {
                        unreachable!();
                    };
                    children[index].clone()
                };
                self.run_nodes_if(&child_edge, kind, low, high, accept)?
            }
        };
        match step {
            RunStep::Fallback => Ok(RunStep::Fallback),
            RunStep::Rejected => Ok(RunStep::Rejected),
            RunStep::EmptiesLeaf => {
                if level != 1 || len <= 2 {
                    return Ok(RunStep::Fallback);
                }
                let root_edge = self.nodes[id].edge.clone();
                let node = self.take(&root_edge, kind)?;
                let Entries::Branch(children) = node.entries else {
                    unreachable!();
                };
                Ok(RunStep::Replaced(Edges::One(
                    self.drop_leaf(kind, &node.edge, children, index)?,
                )))
            }
            RunStep::Replaced(replacements) => Ok(RunStep::Replaced(self.replace_child_in_place(
                id,
                kind,
                index,
                replacements,
            )?)),
        }
    }

    /// Remove every record in `[low, high)` with one path copy, when they sit
    /// in one leaf that keeps another record. Returns `None`, having changed
    /// nothing, when the range holds nothing, spans leaves, or would empty
    /// its leaf; the caller then removes the records one at a time.
    #[cfg(test)]
    pub fn remove_run(
        &mut self,
        root: &Edge,
        kind: TreeKind,
        low: &[u8],
        high: &[u8],
    ) -> Result<Option<Edge>> {
        match self.remove_run_if(root, kind, low, high, |_, _| Ok(true))? {
            RunOutcome::Removed(edge) => Ok(Some(edge)),
            RunOutcome::Rejected | RunOutcome::Fallback => Ok(None),
        }
    }

    pub fn remove(&mut self, root: Edge, kind: TreeKind, key: &[u8]) -> Result<Edge> {
        let root_draft = match root.link {
            Link::Draft(id) => {
                if self.in_place && self.try_remove_at_draft_finger(id, kind, key)? {
                    return Ok(root);
                }
                Some(id)
            }
            Link::Disk(_) => None,
        };
        match self.remove_nodes(&root, kind, key, root_draft, true)? {
            Removal::Absent => Ok(root),
            Removal::EmptiesLeaf => self.remove_interval(root, kind, key),
            Removal::Replaced(Edges::Unchanged) => Ok(root),
            Removal::Replaced(Edges::One(edge)) => Ok(edge),
            Removal::Replaced(Edges::Many(mut roots)) if roots.len() == 1 => roots
                .pop()
                .ok_or(Error::Corrupt("removal produced no replacement")),
            Removal::Replaced(Edges::Many(roots)) => self.branch(kind, roots),
        }
    }

    fn remove_interval(&mut self, root: Edge, kind: TreeKind, key: &[u8]) -> Result<Edge> {
        let (left, right) = self.split(root, kind, key)?;
        let mut after = key.to_vec();
        after.push(0);
        let (old, right) = self.split(
            right.ok_or(Error::Corrupt("missing remove interval"))?,
            kind,
            &after,
        )?;
        if let Some(old) = old {
            self.retire_root(&old);
        }
        match self.join(left, right, kind)? {
            Some(root) => Ok(root),
            None => self.leaf(kind, Leaf::default()),
        }
    }

    pub fn detach(&mut self, root: Edge, low: &[u8], high: &[u8]) -> Result<(Edge, Option<Edge>)> {
        if low >= high {
            return Err(Error::InvalidInput("empty detach interval"));
        }
        let (left, rest) = self.split(root, TreeKind::Catalog, low)?;
        let (detached, right) = if let Some(rest) = rest {
            self.split(rest, TreeKind::Catalog, high)?
        } else {
            (None, None)
        };
        let kept = match self.join(left, right, TreeKind::Catalog)? {
            Some(root) => root,
            None => self.leaf(TreeKind::Catalog, Leaf::default())?,
        };
        Ok((kept, detached))
    }

    /// Draft pages this transaction has built, including discarded ones. The
    /// maintenance planner fills a plan up to a fraction of `MAX_DRAFTS`.
    pub fn drafts(&self) -> usize {
        self.drafts
    }

    pub fn draft_ids(&self, roots: &[Edge]) -> Result<BTreeSet<usize>> {
        if self.drafts > MAX_DRAFTS || self.reads > MAX_READS {
            return Err(Error::LimitExceeded);
        }
        let mut pending: Vec<_> = roots.iter().map(|root| root.link).collect();
        let mut ids = BTreeSet::new();
        let mut disk_blocks = BTreeSet::new();
        while let Some(link) = pending.pop() {
            match link {
                Link::Disk(reference) => {
                    if !disk_blocks.insert(reference.block) {
                        return Err(Error::InvalidInput("disk subtree has multiple owners"));
                    }
                    if self.retired.contains(&reference.block) {
                        return Err(Error::InvalidInput("retired page remains reachable"));
                    }
                }
                Link::Draft(id) => {
                    if !ids.insert(id) {
                        return Err(Error::InvalidInput("draft node has multiple owners"));
                    }
                    let node = self
                        .nodes
                        .get(id)
                        .ok_or(Error::InvalidInput("unknown draft node"))?;
                    if let Entries::Branch(children) = &node.entries {
                        pending.extend(children.iter().map(|child| child.link));
                    }
                }
            }
        }
        Ok(ids)
    }

    /// Encode each assigned draft at its block, and return with each page the
    /// node `load_disk` would rebuild from it, for the volume to cache once the
    /// publication commits.
    #[cfg(any(test, feature = "fuzzing"))]
    pub fn encode(&self, assignments: &BTreeMap<usize, u64>) -> Result<Encoded> {
        let mut pages = Vec::with_capacity(assignments.len());
        let mut built = Vec::with_capacity(assignments.len());
        for (id, block) in assignments {
            let node = self
                .nodes
                .get(*id)
                .ok_or(Error::InvalidInput("unknown draft node"))?;
            let reference = TreeRef {
                block: *block,
                generation: self.generation,
            };
            // A branch's records: each child's minimum and its reference.
            let mut references = Vec::new();
            let entries = match &node.entries {
                Entries::Leaf(records) => Entries::Leaf(records.clone()),
                Entries::Branch(children) => {
                    let mut resolved = Vec::with_capacity(children.len());
                    for child in children.iter() {
                        let child_ref = self.resolve(child, assignments)?;
                        let mut bytes = [0; 16];
                        bytes[..8].copy_from_slice(&child_ref.block.to_le_bytes());
                        bytes[8..].copy_from_slice(&child_ref.generation.to_le_bytes());
                        references.push(bytes);
                        resolved.push(Edge {
                            link: Link::Disk(child_ref),
                            ..child.clone()
                        });
                    }
                    Entries::Branch(resolved.into())
                }
            };
            let slices: Vec<(&[u8], &[u8])> = match &entries {
                Entries::Leaf(records) => records.slices(),
                Entries::Branch(children) => children
                    .iter()
                    .zip(&references)
                    .map(|(child, reference)| (child.minimum.as_ref(), &reference[..]))
                    .collect(),
            };
            let page = encode_node(
                reference,
                &self.base.uuid,
                node.kind,
                &slices,
                self.base.blocks,
                node.edge.level,
                node.edge.data_blocks,
            )?;
            let edge = Edge {
                link: Link::Disk(reference),
                minimum: slices
                    .first()
                    .map_or_else(|| Key::from(&[][..]), |(key, _)| Key::from(*key)),
                level: node.edge.level,
                data_blocks: node.edge.data_blocks,
            };
            drop(slices);
            let node = Node {
                kind: node.kind,
                entries,
                edge,
            };
            #[cfg(debug_assertions)]
            self.assert_rebuilds(&page, reference, &node);
            pages.push((*block, page));
            built.push(Built { reference, node });
        }
        Ok((pages, built))
    }

    /// Consuming-node encoder used by `Transaction::seal`: moves clean leaves
    /// straight into `Built` instead of cloning every leaf buffer.
    pub fn encode_mut(&mut self, assignments: &BTreeMap<usize, u64>) -> Result<Encoded> {
        let mut pages = Vec::with_capacity(assignments.len());
        let mut built = Vec::with_capacity(assignments.len());
        for (&id, &block) in assignments {
            let reference = TreeRef {
                block,
                generation: self.generation,
            };
            let (kind, level, data_blocks) = {
                let node = self
                    .nodes
                    .get(id)
                    .ok_or(Error::InvalidInput("unknown draft node"))?;
                (node.kind, node.edge.level, node.edge.data_blocks)
            };
            let mut references = Vec::new();
            let is_leaf = matches!(self.nodes[id].entries, Entries::Leaf(_));
            let entries = if is_leaf {
                let Entries::Leaf(records) = &mut self.nodes[id].entries else {
                    unreachable!();
                };
                if records.dead == 0 {
                    Entries::Leaf(std::mem::take(records))
                } else {
                    Entries::Leaf(records.clone())
                }
            } else {
                let Entries::Branch(children) = &self.nodes[id].entries else {
                    unreachable!();
                };
                let mut resolved = Vec::with_capacity(children.len());
                for child in children.iter() {
                    let child_ref = self.resolve(child, assignments)?;
                    let mut bytes = [0; 16];
                    bytes[..8].copy_from_slice(&child_ref.block.to_le_bytes());
                    bytes[8..].copy_from_slice(&child_ref.generation.to_le_bytes());
                    references.push(bytes);
                    resolved.push(Edge {
                        link: Link::Disk(child_ref),
                        ..child.clone()
                    });
                }
                Entries::Branch(resolved.into())
            };
            let slices: Vec<(&[u8], &[u8])> = match &entries {
                Entries::Leaf(records) => records.slices(),
                Entries::Branch(children) => children
                    .iter()
                    .zip(&references)
                    .map(|(child, reference)| (child.minimum.as_ref(), &reference[..]))
                    .collect(),
            };
            let page = encode_node(
                reference,
                &self.base.uuid,
                kind,
                &slices,
                self.base.blocks,
                level,
                data_blocks,
            )?;
            let edge = Edge {
                link: Link::Disk(reference),
                minimum: slices
                    .first()
                    .map_or_else(|| Key::from(&[][..]), |(key, _)| Key::from(*key)),
                level,
                data_blocks,
            };
            drop(slices);
            let node = Node {
                kind,
                entries,
                edge,
            };
            #[cfg(debug_assertions)]
            self.assert_rebuilds(&page, reference, &node);
            pages.push((block, page));
            built.push(Built { reference, node });
        }
        Ok((pages, built))
    }

    /// Test and debug builds prove that a built node is the one `load_disk`
    /// would rebuild from its page, including the checks a branch load makes
    /// on its children. Release builds trust the encoder, which is the saving.
    #[cfg(debug_assertions)]
    fn assert_rebuilds(&self, page: &Page, reference: TreeRef, node: &Node) {
        let decoded = decode_page(
            &page.0[..],
            reference,
            &self.base.uuid,
            node.kind,
            self.generation,
            None,
            self.base.blocks,
        )
        .expect("a built page decodes");
        let minimum = decoded.records.first().map_or(&[][..], |(key, _)| *key);
        assert_eq!(minimum, node.edge.minimum.as_ref(), "built minimum");
        assert_eq!(decoded.level, node.edge.level, "built level");
        assert_eq!(
            decoded.data_blocks, node.edge.data_blocks,
            "built data blocks"
        );
        match &node.entries {
            Entries::Leaf(records) => {
                assert_eq!(decoded.records.len(), records.len(), "built leaf length");
                for ((key, value), (k, v)) in decoded.records.iter().zip(records.iter()) {
                    assert_eq!((*key, *value), (k, v), "built leaf");
                }
            }
            Entries::Branch(children) => {
                assert_eq!(decoded.records.len(), children.len(), "built branch length");
                let mut total = 0u64;
                for ((key, value), child) in decoded.records.iter().zip(children.iter()) {
                    assert_eq!(*key, child.minimum.as_ref(), "built child minimum");
                    let reference = tree_ref(value).expect("built child reference");
                    assert_eq!(Link::Disk(reference), child.link, "built child link");
                    assert!(
                        !child.minimum.is_empty() && child.level + 1 == node.edge.level,
                        "built child level"
                    );
                    total += child.data_blocks;
                }
                assert_eq!(total, node.edge.data_blocks, "built subtree total");
            }
        }
    }

    pub fn resolve(&self, edge: &Edge, assignments: &BTreeMap<usize, u64>) -> Result<TreeRef> {
        match edge.link {
            Link::Disk(reference) => Ok(reference),
            Link::Draft(id) => Ok(TreeRef {
                block: *assignments
                    .get(&id)
                    .ok_or(Error::InvalidInput("unassigned draft page"))?,
                generation: self.generation,
            }),
        }
    }
}

pub(crate) fn tree_ref(bytes: &[u8]) -> Result<TreeRef> {
    if bytes.len() != 16 {
        return Err(Error::Corrupt("tree reference length"));
    }
    Ok(TreeRef {
        block: u64_le(&bytes[..8])?,
        generation: u64_le(&bytes[8..])?,
    })
}

pub(crate) fn u64_le(bytes: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(
        bytes
            .try_into()
            .map_err(|_| Error::Corrupt("u64 field length"))?,
    ))
}

/// Packs entries greedily into chunks of at most `PAYLOAD` bytes, keeping at
/// least `minimum` entries in each chunk that follows an overflow.
///
/// Greedy packing alone leaves a nearly empty final chunk when an entry lands
/// at the front of a full page, so repeated front insertion would spill a new
/// page per insertion. Evening out the last two chunks makes it split once.
/// An `append` (a new last key) keeps earlier chunks full instead: an even
/// split would leave the left page half full forever, since later appends
/// land to its right.
fn pack<T>(
    entries: Vec<T>,
    size: impl Fn(&T) -> usize,
    minimum: usize,
    append: bool,
) -> Vec<Vec<T>> {
    // Most edits do not split their page: return the entries as they are
    // rather than rebuilding them one by one into a growing chunk.
    if entries.iter().map(&size).sum::<usize>() <= PAYLOAD {
        return vec![entries];
    }
    let mut chunks: Vec<(Vec<T>, usize)> = vec![(Vec::new(), 0)];
    for entry in entries {
        let bytes = size(&entry);
        if chunks
            .last()
            .is_some_and(|(_, used)| used + bytes > PAYLOAD)
        {
            chunks.push((Vec::new(), 0));
        }
        if let Some((chunk, used)) = chunks.last_mut() {
            *used += bytes;
            chunk.push(entry);
        }
    }
    if let [.., previous, last] = chunks.as_mut_slice() {
        while previous.0.len() > minimum {
            let Some(bytes) = previous.0.last().map(&size) else {
                break;
            };
            if last.0.len() >= minimum && (append || last.1 + bytes > previous.1 - bytes) {
                break;
            }
            if let Some(entry) = previous.0.pop() {
                previous.1 -= bytes;
                last.1 += bytes;
                last.0.insert(0, entry);
            }
        }
    }
    chunks.into_iter().map(|(chunk, _)| chunk).collect()
}

pub(crate) fn u64_be(bytes: &[u8]) -> Result<u64> {
    Ok(u64::from_be_bytes(
        bytes
            .try_into()
            .map_err(|_| Error::Corrupt("u64 field length"))?,
    ))
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz(data: &[u8]) {
    use crate::MountMode;
    use crate::volume::model::{FaultDevice, GEOMETRY, formatted_volume};
    let image = formatted_volume().into_model_image();
    let mut base = Root::decode(&image[&256].0[..], 256, GEOMETRY).expect("fixture root");
    let mut device = FaultDevice::new(image, MountMode::ReadWrite);
    let mut expected = BTreeMap::new();
    let mut next_block = 1024;
    for batch in data.chunks(32).take(2) {
        let mut forest = Forest::new(&mut device, &base).expect("edit forest");
        let mut root = forest
            .root(base.cleanup, TreeKind::Cleanup)
            .expect("tree root");
        if base.generation == 1 && data.first().is_some_and(|byte| byte & 2 != 0) {
            let records: Vec<_> = (1..=400u64)
                .map(|id| {
                    let mut key = vec![3];
                    key.extend_from_slice(&id.to_be_bytes());
                    (key, Vec::new())
                })
                .collect();
            expected.extend(records.iter().cloned());
            let records =
                Leaf::from_records(records.iter().map(|(k, v)| (k.as_slice(), v.as_slice())))
                    .expect("seed records");
            let leaves = forest
                .pack_leaves(TreeKind::Cleanup, records, false)
                .expect("seed leaves");
            root = forest
                .branch(TreeKind::Cleanup, leaves)
                .expect("seed branch");
        }
        for action in batch.as_chunks::<2>().0 {
            let mut key = vec![3];
            key.extend_from_slice(&(u64::from(action[1]) + 1).to_be_bytes());
            if action[0] & 1 == 0 {
                root = forest
                    .put(root, TreeKind::Cleanup, &key, &[])
                    .expect("insert");
                expected.insert(key, vec![]);
            } else {
                root = forest
                    .remove(root, TreeKind::Cleanup, &key)
                    .expect("remove");
                expected.remove(&key);
            }
        }
        let mut actual = BTreeMap::new();
        let mut cursor = Vec::new();
        loop {
            let records = forest
                .scan(&root, TreeKind::Cleanup, &cursor, 64)
                .expect("scan");
            if records.is_empty() {
                break;
            }
            cursor = records.last().expect("nonempty page").0.clone();
            cursor.push(0);
            actual.extend(records);
        }
        assert_eq!(actual, expected);
        let cut = [3, 0, 0, 0, 0, 0, 0, 0, 128];
        let (left, right) = forest.split(root, TreeKind::Cleanup, &cut).expect("split");
        let root = forest
            .join(left, right, TreeKind::Cleanup)
            .expect("join")
            .expect("root");
        let ids = forest
            .draft_ids(std::slice::from_ref(&root))
            .expect("ownership");
        let assignments = ids
            .iter()
            .map(|id| {
                next_block += 1;
                (*id, next_block)
            })
            .collect();
        let reference = forest.resolve(&root, &assignments).expect("assigned root");
        let (writes, _) = forest.encode(&assignments).expect("encoded edits");
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.cleanup = reference;
        base.generation += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MountMode;
    use crate::format::encode_leaf;
    use crate::volume::model::{FaultDevice, GEOMETRY, UUID};

    fn initial() -> (FaultDevice, Root) {
        let reference = |block| TreeRef {
            block,
            generation: 1,
        };
        let root = Root {
            label: None,
            uuid: UUID,
            revision: crate::format::REVISION,
            generation: 1,
            blocks: GEOMETRY.blocks(),
            catalog: reference(512),
            allocation: reference(513),
            cleanup: reference(514),
            next_object: 2,
            free_blocks: GEOMETRY.blocks() - 1027,
            next_job: 1,
            workspace: TreeRef {
                block: 32,
                generation: 1,
            },
            workspace_cursor: 0,
        };
        let leaf = encode_leaf(root.cleanup, &UUID, TreeKind::Cleanup, &[], root.blocks).unwrap();
        (
            FaultDevice::new(BTreeMap::from([(514, leaf)]), MountMode::ReadWrite),
            root,
        )
    }

    fn key(id: u64) -> Vec<u8> {
        let mut key = vec![3];
        key.extend_from_slice(&id.to_be_bytes());
        key
    }

    /// A leaf of one record.
    fn one(key: &[u8], value: &[u8]) -> Leaf {
        Leaf::from_records([(key, value)]).unwrap()
    }

    #[test]
    fn leaf_edits_and_compaction_preserve_records() {
        let mut leaf = Leaf::from_records([
            (&b"a"[..], &b"one"[..]),
            (&b"c"[..], &b"three"[..]),
            (&b"d"[..], &b"four"[..]),
        ])
        .unwrap();
        leaf.insert(1, b"b", b"two").unwrap();
        let before = leaf.clone();
        leaf.replace_value(2, b"THREE").unwrap();
        assert_eq!(leaf.record(2), (&b"c"[..], &b"THREE"[..]));
        assert_eq!(before.record(2), (&b"c"[..], &b"three"[..]));
        assert_eq!(leaf.record(3), before.record(3));
        leaf.replace_value(2, b"replacement").unwrap();
        leaf.remove(0);
        assert!(leaf.dead > 0);
        let counted = |leaf: &Leaf| -> usize {
            leaf.iter()
                .map(|(key, value)| 4 + key.len() + value.len())
                .sum()
        };
        assert_eq!(leaf.payload(), counted(&leaf));
        let copy = leaf.clone();
        assert_eq!(copy.dead, 0);
        assert_eq!(copy.bytes.len(), leaf.bytes.len() - leaf.dead);
        assert_eq!(copy.slices(), leaf.slices());
        assert_eq!(copy.payload(), counted(&copy));
        let right = leaf.split_off(1).unwrap();
        assert_eq!(leaf.payload(), counted(&leaf));
        leaf.append(&right).unwrap();
        assert_eq!(leaf.payload(), counted(&leaf));
        assert_eq!(leaf.slices(), copy.slices());
        assert_eq!(leaf.record(0), (&b"b"[..], &b"two"[..]));
        assert_eq!(leaf.record(1), (&b"c"[..], &b"replacement"[..]));
        leaf.remove_range(0..leaf.len());
        let empty = leaf.clone();
        assert!(empty.is_empty());
        assert!(empty.bytes.is_empty());
    }

    #[test]
    fn appends_keep_the_left_page_full_and_inserts_split_evenly() {
        // 402 records of 10 bytes: one more than a 4,016-byte payload holds.
        let entries: Vec<u32> = (0..=PAYLOAD as u32 / 10).collect();
        let sizes = |chunks: &[Vec<u32>]| chunks.iter().map(Vec::len).collect::<Vec<_>>();
        assert_eq!(sizes(&pack(entries.clone(), |_| 10, 1, true)), [401, 1]);
        assert_eq!(sizes(&pack(entries.clone(), |_| 10, 1, false)), [201, 201]);
        // A branch keeps its minimum child count in the new page.
        assert_eq!(sizes(&pack(entries, |_| 10, 2, true)), [400, 2]);
    }

    #[test]
    fn keys_compare_by_their_bytes_inline_or_shared() {
        let bytes: Vec<u8> = (0..=KEY_INLINE as u8 + 1).collect();
        let keys: Vec<Key> = (0..=bytes.len())
            .map(|len| Key::from(&bytes[..len]))
            .collect();
        assert!(matches!(keys[KEY_INLINE], Key::Inline { .. }));
        assert!(matches!(keys[KEY_INLINE + 1], Key::Shared(_)));
        for (len, key) in keys.iter().enumerate() {
            assert_eq!(key.as_ref(), &bytes[..len]);
            assert!(*key == key.clone());
            // A prefix sorts first, across the inline bound too.
            assert!(keys[..len].iter().all(|shorter| shorter < key));
        }
    }

    /// Each version of a branch reads as its own children, whether it shares
    /// its base, patches it, or has outgrown its patches.
    #[test]
    fn branch_versions_keep_their_own_children() {
        let child = |link: Link, index: usize| Edge {
            link,
            minimum: Key::from(&[2 * index as u8 + 1][..]),
            level: 0,
            data_blocks: index as u64,
        };
        let seen = |edge: &Edge| (edge.link, edge.minimum.to_vec(), edge.data_blocks);
        let same = |branch: &Branch, model: &[Edge]| {
            let expected: Vec<_> = model.iter().map(seen).collect();
            assert_eq!(branch.iter().map(seen).collect::<Vec<_>>(), expected);
            assert_eq!(
                branch
                    .clone()
                    .into_vec()
                    .iter()
                    .map(seen)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(branch.len(), model.len());
            assert_eq!(branch.last().map(seen), expected.last().cloned());
            assert!(branch.get(model.len()).is_none());
            for key in 0..=2 * model.len() as u8 + 1 {
                assert_eq!(
                    branch.partition_point(|child| child.minimum.as_ref() <= &[key][..]),
                    model.partition_point(|child| child.minimum.as_ref() <= &[key][..]),
                );
            }
        };
        let disk = |index: usize| {
            Link::Disk(TreeRef {
                block: 1000 + index as u64,
                generation: 1,
            })
        };
        let mut model: Vec<Edge> = (0..20).map(|index| child(disk(index), index)).collect();
        let mut branch = Branch::from(model.clone());
        let mut older: Vec<(Branch, Vec<Edge>)> = Vec::new();
        for step in 0..300 {
            // An older version usually shares the base, so the edit is a
            // patch; with none left it is made in place.
            older.push((branch.clone(), model.clone()));
            if step % 7 == 6 {
                older.clear();
            }
            let index = step * 7 % model.len();
            let new = child(Link::Draft(step), index);
            let same_min = branch[index].minimum == new.minimum;
            branch.set(index, new.clone(), same_min);
            model[index] = new;
            assert!(branch.patches.len() <= PATCHES);
            same(&branch, &model);
            for (branch, model) in &older {
                same(branch, model);
            }
            if step % 13 == 12 {
                // As `compact` does: every draft link a live node holds.
                let renumber = |link: &mut Link| {
                    if let Link::Draft(id) = link {
                        *id += 1000;
                    }
                };
                branch.relink(renumber);
                model.iter_mut().for_each(|child| renumber(&mut child.link));
                same(&branch, &model);
                for (branch, model) in &older {
                    same(branch, model);
                }
            }
        }
    }

    /// A child that a patch hides may link to a draft `compact` dropped,
    /// which has no new number: renumbering must not reach it.
    #[test]
    fn renumbering_skips_children_that_patches_hide() {
        let child = |id: usize| Edge {
            link: Link::Draft(id),
            minimum: Key::from(&b"k"[..]),
            level: 0,
            data_blocks: 0,
        };
        let renumber = |link: &mut Link| match link {
            Link::Draft(7) => panic!("renumbered a hidden child"),
            Link::Draft(id) => *id += 100,
            Link::Disk(_) => {}
        };
        for shared in [true, false] {
            let mut branch = Branch::from(vec![child(1), child(7)]);
            let older = branch.clone();
            branch.set(1, child(8), true);
            assert_eq!(branch.patches.len(), 1);
            // Dropped here unless shared, leaving the patch on an unshared base.
            let older = shared.then_some(older);
            branch.relink(renumber);
            let links: Vec<Link> = branch.iter().map(|child| child.link).collect();
            assert_eq!(links, [Link::Draft(101), Link::Draft(108)]);
            if let Some(older) = older {
                assert_eq!(older[1].link, Link::Draft(7));
            }
        }
    }

    #[test]
    fn a_full_cache_drops_leaves_and_keeps_branches() {
        let node = |level: u8| Node {
            kind: TreeKind::Catalog,
            entries: if level == 0 {
                Entries::Leaf(Leaf::default())
            } else {
                Entries::Branch(Branch::default())
            },
            edge: Edge {
                link: Link::Draft(0),
                minimum: Key::from(&b"k"[..]),
                level,
                data_blocks: 0,
            },
        };
        let at = |block: u64| TreeRef {
            block,
            generation: 1,
        };
        let mut cache = Cache::default();
        cache.insert(at(1), node(1));
        for block in 2..=CACHE_PAGES as u64 + 1 {
            cache.insert(at(block), node(0));
        }
        // The overflow dropped every leaf but kept the branch.
        assert!(cache.nodes.contains_key(&(1, 1, TreeKind::Catalog)));
        assert_eq!(cache.nodes.len(), 2);
        // Branches alone past half the bound still clear the whole cache.
        let mut cache = Cache::default();
        for block in 1..=CACHE_PAGES as u64 {
            cache.insert(at(block), node(1));
        }
        cache.insert(at(0), node(0));
        assert_eq!(cache.nodes.len(), 1);
    }

    #[test]
    fn discarded_drafts_still_count_toward_transaction_work() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        for _ in 0..MAX_DRAFTS {
            forest
                .draft(
                    TreeKind::Cleanup,
                    Entries::Leaf(Leaf::default()),
                    Key::from(&[][..]),
                    0,
                    0,
                )
                .unwrap();
        }
        assert!(matches!(
            forest.leaf(TreeKind::Cleanup, Leaf::default()),
            Err(Error::LimitExceeded)
        ));
        assert!(device.media.borrow().events.is_empty());
    }

    fn materialize(
        forest: &Forest<'_, FaultDevice>,
        edge: &Edge,
        first: u64,
    ) -> (TreeRef, BTreeMap<u64, Page>) {
        let ids = forest.draft_ids(std::slice::from_ref(edge)).unwrap();
        let assigned = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (*id, first + index as u64))
            .collect();
        (
            forest.resolve(edge, &assigned).unwrap(),
            forest.encode(&assigned).unwrap().0.into_iter().collect(),
        )
    }

    // Counts live pages per level reachable from `edge`.
    fn pages_per_level(forest: &mut Forest<'_, FaultDevice>, edge: &Edge) -> Vec<usize> {
        let mut counts = vec![0; usize::from(edge.level) + 1];
        let mut pending = vec![edge.clone()];
        while let Some(edge) = pending.pop() {
            counts[usize::from(edge.level)] += 1;
            if let Entries::Branch(children) =
                forest.load(&edge, TreeKind::Cleanup).unwrap().entries
            {
                pending.extend(children.into_vec());
            }
        }
        counts
    }

    /// Removing every record of some leaves, one at a time and as runs,
    /// drops those leaves from their parents and leaves a tree that reads
    /// back, page by page, with exactly the remaining keys.
    #[test]
    fn emptied_leaves_leave_their_parents() {
        let (mut device, mut base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edge = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        for id in 1..=900u64 {
            edge = forest.put(edge, TreeKind::Cleanup, &key(id), &[]).unwrap();
        }
        for id in 1..=300u64 {
            edge = forest.remove(edge, TreeKind::Cleanup, &key(id)).unwrap();
        }
        let mut id = 300u64;
        while id < 600 {
            if let Some(next) = forest
                .remove_run(&edge, TreeKind::Cleanup, &key(id + 1), &key(id + 51))
                .unwrap()
            {
                edge = next;
            } else {
                for gone in id + 1..id + 51 {
                    edge = forest.remove(edge, TreeKind::Cleanup, &key(gone)).unwrap();
                }
            }
            id += 50;
        }
        let (reference, writes) = materialize(&forest, &edge, 1024);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.cleanup = reference;
        base.generation += 1;
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let edge = forest.root(reference, TreeKind::Cleanup).unwrap();
        let mut seen = Vec::new();
        let mut start = Vec::new();
        loop {
            let page = forest.scan(&edge, TreeKind::Cleanup, &start, 64).unwrap();
            let Some((last, _)) = page.last() else { break };
            start = last.clone();
            start.push(0);
            seen.extend(page.into_iter().map(|(key, _)| key));
        }
        assert_eq!(seen, (601..=900u64).map(key).collect::<Vec<_>>());
    }

    /// `remove_run` drops a range inside one leaf with one copy, and declines,
    /// changing nothing, a range that spans leaves or would empty a leaf.
    #[test]
    fn a_run_inside_one_leaf_is_removed_in_one_copy() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edge = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        for id in 1..=1000u64 {
            edge = forest.put(edge, TreeKind::Cleanup, &key(id), &[]).unwrap();
        }
        assert!(edge.level > 0);
        let drafts = forest.drafts();
        let removed = forest
            .remove_run(&edge, TreeKind::Cleanup, &key(10), &key(13))
            .unwrap()
            .expect("a run inside one leaf");
        assert_eq!(forest.drafts() - drafts, usize::from(edge.level) + 1);
        for id in 1..=1000u64 {
            let found = forest
                .lookup(&removed, TreeKind::Cleanup, &key(id))
                .unwrap();
            assert_eq!(found.is_some(), !(10..13).contains(&id), "key {id}");
        }
        // Spanning every leaf, and a whole one-leaf tree, both decline.
        assert!(
            forest
                .remove_run(&removed, TreeKind::Cleanup, &key(1), &key(1001))
                .unwrap()
                .is_none()
        );
        let single = forest.leaf(TreeKind::Cleanup, one(&key(5), &[])).unwrap();
        assert!(
            forest
                .remove_run(&single, TreeKind::Cleanup, &key(1), &key(9))
                .unwrap()
                .is_none()
        );
    }

    /// A bounded scan stops before `end`, across leaves and branches.
    #[test]
    fn a_bounded_scan_stops_before_its_end() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edge = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        for id in 1..=1000u64 {
            edge = forest.put(edge, TreeKind::Cleanup, &key(id), &[]).unwrap();
        }
        assert!(edge.level > 0);
        for (start, end, limit) in [
            (10, 20, 64),
            (300, 700, 64),
            (5, 6, 64),
            (990, 2000, 64),
            (1, 60, 16),
        ] {
            let keys: Vec<_> = forest
                .scan_before(
                    &edge,
                    TreeKind::Cleanup,
                    &key(start),
                    Some(&key(end)),
                    limit,
                )
                .unwrap()
                .into_iter()
                .map(|(key, _)| key)
                .collect();
            let expected: Vec<_> = (start..end.min(1001)).take(limit).map(key).collect();
            assert_eq!(keys, expected, "{start}..{end}");
        }
    }

    /// A scan reads only as many children as it wants records. A start between
    /// two keys, including the last key of one leaf and the first of the next,
    /// still returns the records that follow it.
    #[test]
    fn a_short_scan_from_a_gap_returns_the_following_records() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edge = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        for id in 1..=1000u64 {
            edge = forest
                .put(edge, TreeKind::Cleanup, &key(2 * id), &[])
                .unwrap();
        }
        assert!(edge.level > 0);
        for gap in (1..=2001u64).step_by(2) {
            for limit in 1..=3 {
                let keys: Vec<_> = forest
                    .scan(&edge, TreeKind::Cleanup, &key(gap), limit)
                    .unwrap()
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                let expected: Vec<_> = (gap + 1..=2000).step_by(2).take(limit).map(key).collect();
                assert_eq!(keys, expected, "from {gap}, limit {limit}");
            }
        }
    }

    /// Compaction keeps exactly the drafts the roots reach, renumbered, so
    /// every lookup answers as before and the ownership walk still passes.
    #[test]
    fn compaction_drops_superseded_drafts_and_keeps_the_trees() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut first = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        let mut second = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        for id in 1..=600u64 {
            first = forest.put(first, TreeKind::Cleanup, &key(id), &[]).unwrap();
            if id % 3 == 0 {
                second = forest
                    .put(second, TreeKind::Cleanup, &key(id), &[])
                    .unwrap();
            }
        }
        let before = forest.drafts();
        let reachable = forest
            .draft_ids(&[first.clone(), second.clone()])
            .unwrap()
            .len();
        assert!(
            reachable * 4 < before,
            "{reachable} of {before} drafts live"
        );
        forest.compact(&mut [&mut first, &mut second], 0);
        assert_eq!(forest.drafts(), reachable);
        assert_eq!(
            forest
                .draft_ids(&[first.clone(), second.clone()])
                .unwrap()
                .len(),
            reachable
        );
        for id in 1..=600u64 {
            assert_eq!(
                forest.lookup(&first, TreeKind::Cleanup, &key(id)).unwrap(),
                Some(Vec::new())
            );
            let expected = (id % 3 == 0).then(Vec::new);
            assert_eq!(
                forest.lookup(&second, TreeKind::Cleanup, &key(id)).unwrap(),
                expected
            );
        }
        // Too few drafts since the last run: nothing moves.
        let drafts = forest.drafts();
        forest.compact(&mut [&mut first, &mut second], 0);
        assert_eq!(forest.drafts(), drafts);
    }

    #[test]
    fn front_insertion_into_full_pages_splits_once() {
        // 13-byte records: 308 fill a 4,016-byte leaf, and 138 fill a branch.
        let full_leaf = |first: u64| {
            let keys: Vec<_> = (first..first + 308).map(key).collect();
            Leaf::from_records(keys.iter().map(|key| (key.as_slice(), &[][..]))).unwrap()
        };
        for (leaves, inserts) in [(1u64, 32u64), (138, 616)] {
            let (mut device, mut base) = initial();
            let mut forest = Forest::new(&mut device, &base).unwrap();
            let children = (0..leaves)
                .map(|leaf| {
                    let edge = forest
                        .leaf(TreeKind::Cleanup, full_leaf(10_000 + leaf * 1000))
                        .unwrap();
                    assert_eq!(pages_per_level(&mut forest, &edge), [1]);
                    edge
                })
                .collect::<Vec<_>>();
            let root = if leaves == 1 {
                children[0].clone()
            } else {
                forest.branch(TreeKind::Cleanup, children).unwrap()
            };
            let (reference, writes) = materialize(&forest, &root, 1024);
            drop(forest);
            device.media.borrow_mut().durable.extend(writes);
            base.cleanup = reference;
            base.generation += 1;

            let mut forest = Forest::new(&mut device, &base).unwrap();
            let mut edge = forest.root(reference, TreeKind::Cleanup).unwrap();
            for id in (1..=inserts).rev() {
                edge = forest.put(edge, TreeKind::Cleanup, &key(id), &[]).unwrap();
            }
            let counts = pages_per_level(&mut forest, &edge);
            eprintln!("leaves={leaves} inserts={inserts} pages per level={counts:?}");
            let records = forest.scan(&edge, TreeKind::Cleanup, &[], 64).unwrap();
            assert_eq!(records.first().unwrap().0, key(1));
            assert!(records.windows(2).all(|pair| pair[0].0 < pair[1].0));
            // Balanced splits add the minimum pages, not one per insertion.
            // Unbalanced packing measured [2, 1] as 33 leaves, and the
            // branch case as three branches where two fit.
            let expected: &[usize] = if leaves == 1 { &[2, 1] } else { &[142, 2, 1] };
            assert_eq!(counts, expected);
            let first = 1024 + 4096;
            let (reference, writes) = materialize(&forest, &edge, first);
            drop(forest);
            device.media.borrow_mut().durable.extend(writes);
            base.cleanup = reference;
            base.generation += 1;
            let mut forest = Forest::new(&mut device, &base).unwrap();
            let reopened = forest.root(reference, TreeKind::Cleanup).unwrap();
            assert_eq!(pages_per_level(&mut forest, &reopened), counts);
        }
    }

    #[test]
    fn ordered_mutations_split_join_and_reopen_match_map() {
        let (mut device, mut base) = initial();
        let mut expected = BTreeMap::new();
        let mut first = 1024;
        let mut random = 42u64;
        for batch in 0..24 {
            let mut forest = Forest::new(&mut device, &base).unwrap();
            let mut edge = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
            for _ in 0..48 {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                let k = key(1 + (random >> 32) % 1100);
                if batch > 8 && random & 3 == 0 {
                    edge = forest.remove(edge, TreeKind::Cleanup, &k).unwrap();
                    expected.remove(&k);
                } else {
                    edge = forest.put(edge, TreeKind::Cleanup, &k, &[]).unwrap();
                    expected.insert(k, Vec::new());
                }
            }
            let mut actual = BTreeMap::new();
            let mut cursor = Vec::new();
            loop {
                let records = forest.scan(&edge, TreeKind::Cleanup, &cursor, 64).unwrap();
                if records.is_empty() {
                    break;
                }
                cursor = records.last().unwrap().0.clone();
                cursor.push(0);
                actual.extend(records);
            }
            assert_eq!(actual, expected);
            for probe in [0, 1, 2, 549, 550, 551, 1099, 1100, 1200] {
                let mut probe = key(probe);
                for between in [false, true] {
                    if between {
                        probe.push(0);
                    }
                    let floor = forest.floor(&edge, TreeKind::Cleanup, &probe).unwrap();
                    let oracle = expected
                        .range(..=probe.clone())
                        .next_back()
                        .map(|(k, v)| (k.clone(), v.clone()));
                    assert_eq!(floor, oracle, "{probe:?}");
                }
            }
            let cut = key(550);
            let (left, right) = forest.split(edge, TreeKind::Cleanup, &cut).unwrap();
            let roots: Vec<_> = [left.clone(), right.clone()]
                .into_iter()
                .flatten()
                .collect();
            forest.draft_ids(&roots).unwrap();
            let joined = forest
                .join(left, right, TreeKind::Cleanup)
                .unwrap()
                .unwrap();
            for k in expected.keys() {
                assert_eq!(
                    forest.lookup(&joined, TreeKind::Cleanup, k).unwrap(),
                    Some(vec![])
                );
            }
            let (reference, writes) = materialize(&forest, &joined, first);
            first += writes.len() as u64;
            drop(forest);
            device.media.borrow_mut().durable.extend(writes);
            base.cleanup = reference;
            base.generation += 1;
        }
        assert!(expected.len() > 300);
    }

    #[test]
    fn inserting_a_bitmap_bounds_growth_when_the_root_splits() {
        let (mut device, mut base) = initial();
        base.blocks = 287 * 16_384;
        device.geometry.byte_len = base.blocks * 4096;
        let bitmap = |group| {
            let mut value = vec![0; 2048];
            if group == 0 {
                value[..64].fill(255);
            }
            value[1024] = 1;
            value
        };
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let leaves = (0..143u64)
            .map(|id| {
                let group = id * 2;
                forest
                    .leaf(
                        TreeKind::Allocation,
                        one(&group.to_be_bytes(), &bitmap(group)),
                    )
                    .unwrap()
            })
            .collect();
        let root = forest.branch(TreeKind::Allocation, leaves).unwrap();
        assert_eq!(root.level, 1);
        let (reference, writes) = materialize(&forest, &root, 1024);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.allocation = reference;
        base.generation += 1;
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let root = forest.root(reference, TreeKind::Allocation).unwrap();
        let key = 143u64.to_be_bytes();
        let new = forest
            .put(root.clone(), TreeKind::Allocation, &key, &bitmap(143))
            .unwrap();
        assert_eq!(new.level, 2);
        assert_eq!(
            forest.draft_ids(std::slice::from_ref(&new)).unwrap().len(),
            5
        );
        assert_eq!(forest.retired.len(), 2);
        assert_eq!(
            forest.lookup(&root, TreeKind::Allocation, &key).unwrap(),
            None
        );
        assert_eq!(
            forest.lookup(&new, TreeKind::Allocation, &key).unwrap(),
            Some(bitmap(143))
        );
        materialize(&forest, &new, 2048);
        assert!(device.media.borrow().events.is_empty());
    }

    #[test]
    fn fixed_width_replacement_updates_totals_and_validates_the_record() {
        let (mut device, mut base) = initial();
        let mut key = 2u64.to_be_bytes().to_vec();
        key.push(3);
        key.extend_from_slice(&0u64.to_be_bytes());
        let mut value = 8192u64.to_le_bytes().to_vec();
        value.extend_from_slice(&1u32.to_le_bytes());
        value.extend_from_slice(&[0; 4]);
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let edge = forest.leaf(TreeKind::Catalog, one(&key, &value)).unwrap();
        let (reference, writes) = materialize(&forest, &edge, 1024);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.catalog = reference;
        base.generation += 1;
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let edge = forest.root(reference, TreeKind::Catalog).unwrap();
        for (key, value) in [(vec![0], value.clone()), (key.clone(), vec![])] {
            assert!(
                forest
                    .put(edge.clone(), TreeKind::Catalog, &key, &value)
                    .is_err()
            );
            assert_eq!(forest.drafts, 0);
            assert!(forest.retired.is_empty());
        }
        value[8..12].copy_from_slice(&2u32.to_le_bytes());
        let edge = forest.put(edge, TreeKind::Catalog, &key, &value).unwrap();
        assert_eq!(edge.data_blocks, 2);
        assert_eq!(forest.drafts, 1);
        assert_eq!(forest.retired, BTreeSet::from([reference.block]));
        let (reference, writes) = materialize(&forest, &edge, 2048);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.catalog = reference;
        base.generation += 1;
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let edge = forest.root(reference, TreeKind::Catalog).unwrap();
        assert_eq!(edge.data_blocks, 2);
        assert_eq!(
            forest.lookup(&edge, TreeKind::Catalog, &key).unwrap(),
            Some(value.clone())
        );
        value[8..12].fill(0);
        assert!(matches!(
            forest.put(edge, TreeKind::Catalog, &key, &value),
            Err(Error::InvalidInput(_))
        ));
        assert!(device.media.borrow().events.is_empty());
    }

    #[test]
    fn maximum_height_edits_preserve_levels_and_reject_cycles() {
        let (mut device, mut base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edges: Vec<_> = (1..=128u64)
            .map(|id| forest.leaf(TreeKind::Cleanup, one(&key(id), &[])).unwrap())
            .collect();
        for _ in 0..7 {
            edges = edges
                .chunks(2)
                .map(|children| forest.branch(TreeKind::Cleanup, children.to_vec()).unwrap())
                .collect();
        }
        let root = edges.pop().unwrap();
        assert_eq!(root.level, 7);
        assert!(matches!(
            forest.branch(TreeKind::Cleanup, vec![root.clone(), root.clone()]),
            Err(Error::LimitExceeded)
        ));
        let (reference, writes) = materialize(&forest, &root, 1024);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.cleanup = reference;
        base.generation += 1;
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let root = forest.root(reference, TreeKind::Cleanup).unwrap();
        let root = forest.put(root, TreeKind::Cleanup, &key(64), &[]).unwrap();
        assert_eq!(
            forest.draft_ids(std::slice::from_ref(&root)).unwrap().len(),
            8
        );
        assert_eq!(forest.retired.len(), 8);
        assert_eq!(forest.drafts, 8);
        let root = forest.remove(root, TreeKind::Cleanup, &key(63)).unwrap();
        let root = forest.put(root, TreeKind::Cleanup, &key(129), &[]).unwrap();
        let (left, right) = forest.split(root, TreeKind::Cleanup, &key(64)).unwrap();
        let root = forest
            .join(left, right, TreeKind::Cleanup)
            .unwrap()
            .unwrap();
        for id in 1..=129 {
            assert_eq!(
                forest
                    .lookup(&root, TreeKind::Cleanup, &key(id))
                    .unwrap()
                    .is_some(),
                id != 63
            );
        }
        forest.draft_ids(&[root]).unwrap();
        drop(forest);
        let mut media = device.media.borrow_mut();
        let page = media.durable.get_mut(&reference.block).unwrap();
        let value_offset = 80 + 4 + 9;
        page.0[value_offset..value_offset + 8].copy_from_slice(&reference.block.to_le_bytes());
        page.0[value_offset + 8..value_offset + 16]
            .copy_from_slice(&reference.generation.to_le_bytes());
        page.0[64..68].fill(0);
        let crc = crate::format::crc32c(&page.0[..]);
        page.0[64..68].copy_from_slice(&crc.to_le_bytes());
        drop(media);
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let root = forest.root(reference, TreeKind::Cleanup).unwrap();
        assert!(matches!(
            forest.lookup(&root, TreeKind::Cleanup, &key(1)),
            Err(Error::Corrupt(_))
        ));
    }

    /// Small enough to interpret under Miri, and still covers both removal
    /// paths: a leaf that keeps records, and the last record of a leaf.
    #[test]
    fn removals_from_a_prebuilt_tree_take_both_paths() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let leaves: Vec<_> = (0..4u64)
            .map(|leaf| {
                let keys: Vec<_> = (0..3u64).map(|slot| key(1 + leaf * 3 + slot)).collect();
                let records =
                    Leaf::from_records(keys.iter().map(|key| (key.as_slice(), &[][..]))).unwrap();
                forest.leaf(TreeKind::Cleanup, records).unwrap()
            })
            .collect();
        let pairs: Vec<_> = leaves
            .chunks(2)
            .map(|children| forest.branch(TreeKind::Cleanup, children.to_vec()).unwrap())
            .collect();
        let mut edge = forest.branch(TreeKind::Cleanup, pairs).unwrap();
        assert_eq!(edge.level, 2);
        for id in 1..=12u64 {
            edge = forest.remove(edge, TreeKind::Cleanup, &key(id)).unwrap();
            assert_eq!(
                forest.lookup(&edge, TreeKind::Cleanup, &key(id)).unwrap(),
                None
            );
            for later in id + 1..=12 {
                assert_eq!(
                    forest
                        .lookup(&edge, TreeKind::Cleanup, &key(later))
                        .unwrap(),
                    Some(vec![]),
                    "removing {id} lost {later}"
                );
            }
        }
        assert_eq!(edge.level, 0);
        assert!(
            forest
                .scan(&edge, TreeKind::Cleanup, &[], 8)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn removing_every_record_keeps_levels_even_and_ends_empty() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edge = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        // Enough records for several leaves under a branch, so removals take
        // the copied-path case and, on a leaf's last record, the interval case.
        let ids: Vec<u64> = (1..=900).collect();
        for id in &ids {
            edge = forest.put(edge, TreeKind::Cleanup, &key(*id), &[]).unwrap();
        }
        assert!(edge.level > 0, "expected a branching tree");
        // Removing from the middle outwards empties interior leaves first.
        let order: Vec<u64> = ids
            .iter()
            .rev()
            .step_by(2)
            .chain(ids.iter().step_by(2))
            .copied()
            .collect();
        for (done, id) in order.iter().enumerate() {
            edge = forest.remove(edge, TreeKind::Cleanup, &key(*id)).unwrap();
            assert_eq!(
                forest.lookup(&edge, TreeKind::Cleanup, &key(*id)).unwrap(),
                None
            );
            if done % 97 == 0 {
                for other in order[done + 1..].iter() {
                    assert_eq!(
                        forest
                            .lookup(&edge, TreeKind::Cleanup, &key(*other))
                            .unwrap(),
                        Some(vec![]),
                        "removing {id} lost {other}"
                    );
                }
            }
        }
        assert_eq!(edge.level, 0);
        assert!(
            forest
                .scan(&edge, TreeKind::Cleanup, &[], 64)
                .unwrap()
                .is_empty()
        );
        // A removal that misses replaces nothing.
        let same = forest
            .remove(edge.clone(), TreeKind::Cleanup, &key(7))
            .unwrap();
        assert_eq!(same.level, edge.level);
    }

    /// Lookups that start at the last leaf answer as a descent does, for
    /// present and absent keys in every leaf, and a later root is searched
    /// from its own top.
    #[test]
    fn a_lookup_from_the_last_leaf_matches_a_descent() {
        let (mut device, mut base) = initial();
        let extent = |logical: u64| {
            let mut key = 2u64.to_be_bytes().to_vec();
            key.push(3);
            key.extend_from_slice(&logical.to_be_bytes());
            let mut value = (8192 + logical).to_le_bytes().to_vec();
            value.extend_from_slice(&1u32.to_le_bytes());
            value.extend_from_slice(&[0; 4]);
            (key, value)
        };
        // Even extents only, in enough leaves for two levels of branches.
        let mut records = Leaf::default();
        for logical in (0..4800u64).step_by(2) {
            let (key, value) = extent(logical);
            records.push(&key, &value).unwrap();
        }
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edges = forest
            .pack_leaves(TreeKind::Catalog, records, false)
            .unwrap();
        while edges.len() > 1 {
            edges = forest
                .pack_branches(TreeKind::Catalog, edges, false)
                .unwrap();
        }
        let (reference, writes) = materialize(&forest, &edges[0], 1024);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.catalog = reference;
        base.generation += 1;

        let mut cache = Cache::default();
        // Ascending, then scattered, so lookups both stay in a leaf and leave it.
        let order = (0..4800u64).chain((0..4800).map(|step| step * 2_477 % 4800));
        for logical in order {
            let (key, value) = extent(logical);
            let mut cached = Forest::cached(&mut device, &base, Some(&mut cache)).unwrap();
            let root = cached.root(base.catalog, TreeKind::Catalog).unwrap();
            let mut calls = 0;
            let length = cached
                .lookup_with(&root, TreeKind::Catalog, &key, |value| {
                    calls += 1;
                    Ok(value.len())
                })
                .unwrap();
            let found = cached.lookup(&root, TreeKind::Catalog, &key).unwrap();
            assert_eq!(length, found.as_ref().map(Vec::len));
            assert_eq!(calls, usize::from(found.is_some()));
            drop(cached);
            let mut plain = Forest::new(&mut device, &base).unwrap();
            let root = plain.root(base.catalog, TreeKind::Catalog).unwrap();
            assert_eq!(found, plain.lookup(&root, TreeKind::Catalog, &key).unwrap());
            assert_eq!(
                found,
                (logical % 2 == 0).then_some(value),
                "extent {logical}"
            );
        }
        assert!(cache.finger.is_some());

        // Publish an odd extent next to the last key looked up. The finger
        // still names a leaf of the old root, which does not hold it.
        let last = cache.finger.unwrap().leaf;
        let Entries::Leaf(leaf) =
            &cache.nodes[&(last.block, last.generation, TreeKind::Catalog)].entries
        else {
            panic!("the finger names a leaf");
        };
        let neighbour = u64_be(&leaf.key(0)[9..]).unwrap() + 1;
        let (key, value) = extent(neighbour);
        let mut forest = Forest::cached(&mut device, &base, Some(&mut cache)).unwrap();
        let root = forest.root(base.catalog, TreeKind::Catalog).unwrap();
        assert_eq!(forest.lookup(&root, TreeKind::Catalog, &key).unwrap(), None);
        let edge = forest.put(root, TreeKind::Catalog, &key, &value).unwrap();
        let (reference, writes) = materialize(&forest, &edge, 4096);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.catalog = reference;
        base.generation += 1;
        let mut forest = Forest::cached(&mut device, &base, Some(&mut cache)).unwrap();
        let root = forest.root(base.catalog, TreeKind::Catalog).unwrap();
        assert_eq!(
            forest.lookup(&root, TreeKind::Catalog, &key).unwrap(),
            Some(value)
        );
        forest.set_reads(MAX_READS);
        let failed = forest.lookup_with(&root, TreeKind::Catalog, &key, |_| {
            Err::<(), _>(Error::Corrupt("decoder failed"))
        });
        assert!(matches!(failed, Err(Error::LimitExceeded)));
    }

    #[test]
    fn detach_copies_boundaries_and_keeps_disjoint_ownership() {
        let (mut device, mut base) = initial();
        let mut records = Leaf::default();
        for logical in 0..2400u64 {
            let mut key = 2u64.to_be_bytes().to_vec();
            key.push(3);
            key.extend_from_slice(&logical.to_be_bytes());
            let mut value = (8192 + logical).to_le_bytes().to_vec();
            value.extend_from_slice(&1u32.to_le_bytes());
            value.extend_from_slice(&[0; 4]);
            records.push(&key, &value).unwrap();
        }
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut edges = forest
            .pack_leaves(TreeKind::Catalog, records, false)
            .unwrap();
        while edges.len() > 1 {
            edges = forest
                .pack_branches(TreeKind::Catalog, edges, false)
                .unwrap();
        }
        let edge = edges.pop().unwrap();
        let (reference, writes) = materialize(&forest, &edge, 1024);
        drop(forest);
        device.media.borrow_mut().durable.extend(writes);
        base.catalog = reference;
        base.generation += 1;
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let edge = forest.root(base.catalog, TreeKind::Catalog).unwrap();
        let bound = |logical: u64| {
            let mut key = 2u64.to_be_bytes().to_vec();
            key.push(3);
            key.extend_from_slice(&logical.to_be_bytes());
            key
        };
        let (kept, detached) = forest.detach(edge, &bound(123), &bound(2123)).unwrap();
        let detached = detached.unwrap();
        assert_eq!(detached.data_blocks, 2000);
        assert_eq!(kept.data_blocks, 400);
        let ids = forest.draft_ids(&[kept.clone(), detached.clone()]).unwrap();
        assert!(ids.len() < 16, "{} replacement boundary pages", ids.len());
        assert!(forest.retired.len() < 16);
        assert!(
            forest
                .lookup(&kept, TreeKind::Catalog, &bound(2122))
                .unwrap()
                .is_none()
        );
        assert!(
            forest
                .lookup(&detached, TreeKind::Catalog, &bound(2122))
                .unwrap()
                .is_some()
        );
    }

    /// An edit moves the drafts it replaces, so a superseded edge must fail
    /// every read, not answer as an empty tree. Pre-mark roots stay intact.
    #[test]
    fn a_superseded_draft_edge_fails_reads_and_premark_roots_survive_rewind() {
        let (mut device, base) = initial();
        let mut forest = Forest::new(&mut device, &base).unwrap();
        let mut before = forest.root(base.cleanup, TreeKind::Cleanup).unwrap();
        for id in 1..=600u64 {
            before = forest
                .put(before, TreeKind::Cleanup, &key(id), &[])
                .unwrap();
        }
        let mark = forest.mark();
        let first = forest
            .put(before.clone(), TreeKind::Cleanup, &key(1001), &[])
            .unwrap();
        let second = forest
            .put(first.clone(), TreeKind::Cleanup, &key(1002), &[])
            .unwrap();
        assert!(matches!(
            forest.lookup(&first, TreeKind::Cleanup, &key(1001)),
            Err(Error::InvalidInput("unknown draft tree node"))
        ));
        assert!(matches!(
            forest.floor(&first, TreeKind::Cleanup, &key(1001)),
            Err(Error::InvalidInput("unknown draft tree node"))
        ));
        assert!(
            forest
                .lookup(&second, TreeKind::Cleanup, &key(1002))
                .unwrap()
                .is_some()
        );
        forest.rewind(mark);
        for id in 1..=600u64 {
            assert!(
                forest
                    .lookup(&before, TreeKind::Cleanup, &key(id))
                    .unwrap()
                    .is_some()
            );
        }
    }

    /// Random edits in marked operations, about half of them rewound, against
    /// an ordered map. A rewind must restore every record and block total, and
    /// the drafts it leaves must still take edits and encode.
    #[test]
    fn random_operations_and_rewinds_match_a_model() {
        fn catalog_key(object: u64, record: u8, rest: &[u8]) -> Vec<u8> {
            [&object.to_be_bytes()[..], &[record], rest].concat()
        }
        fn records(forest: &mut Forest<'_, FaultDevice>, root: &Edge) -> Vec<Record> {
            let mut found = Vec::new();
            let mut start = Vec::new();
            loop {
                let page = forest.scan(root, TreeKind::Catalog, &start, 64).unwrap();
                let Some((last, _)) = page.last() else {
                    return found;
                };
                start = [last, &[0][..]].concat();
                found.extend(page);
            }
        }
        for seed in 1..=60u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut random = move |bound: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 11) % bound
            };
            let (mut device, mut base) = initial();
            let empty = encode_leaf(
                base.catalog,
                &base.uuid,
                TreeKind::Catalog,
                &[],
                base.blocks,
            )
            .unwrap();
            let block = base.catalog.block;
            device.media.borrow_mut().durable.insert(block, empty);
            let mut forest = Forest::new(&mut device, &base).unwrap();
            forest.enable_in_place_undo();
            let mut root = forest.root(base.catalog, TreeKind::Catalog).unwrap();
            let mut model = BTreeMap::new();
            // Trees of two levels, and of three for a branch below the root.
            let objects = [40, 300, 1500][seed as usize % 3];
            for step in 0..20 {
                let context = format!("seed {seed}, step {step}");
                let mark = forest.mark();
                let before = (root.clone(), model.clone());
                // The first operation fills the tree. Later ones favor its start,
                // where an edit can change a minimum on every level.
                let filling = step == 0;
                let edits = if filling { 4 * objects } else { 1 + random(40) };
                for _ in 0..edits {
                    let near = [objects, 8][random(2) as usize];
                    let object = 10 + random(if filling { objects } else { near });
                    if !filling && random(10) == 0 {
                        // Every record of one object, as an unlink removes them.
                        let low = catalog_key(object, 1, &[]);
                        let high = catalog_key(object, 5, &[]);
                        if let RunOutcome::Removed(next) = forest
                            .remove_run_if(&root, TreeKind::Catalog, &low, &high, |_, _| Ok(true))
                            .unwrap()
                        {
                            root = next;
                            model.retain(|key, _| *key < low || *key >= high);
                        }
                        continue;
                    }
                    // Every object has all record kinds, so any leaf, the first
                    // included, can change both its minimum and its block total.
                    let (key, value) = match random(3) {
                        0 => {
                            let mut inode = vec![0; 128];
                            inode[0] = 1;
                            inode[8] = 1;
                            inode[16..24].copy_from_slice(&random(1 << 30).to_le_bytes());
                            (catalog_key(object, 1, &[]), inode)
                        }
                        1 => {
                            let mut extent = vec![0; 16];
                            extent[..8].copy_from_slice(&(1000 + object * 4).to_le_bytes());
                            extent[8] = 1 + random(4) as u8;
                            (catalog_key(object, 3, &[0; 8]), extent)
                        }
                        _ => {
                            let width = 5 + object as usize % 90;
                            let folded = format!("{object:0width$}");
                            let stored = vec![b'x'; 1 + random(200) as usize];
                            let mut entry = object.to_le_bytes().to_vec();
                            entry.extend([1, 0, stored.len() as u8, 0]);
                            entry.extend(stored);
                            (catalog_key(object, 2, folded.as_bytes()), entry)
                        }
                    };
                    if filling || random(5) < 3 {
                        root = forest.put(root, TreeKind::Catalog, &key, &value).unwrap();
                        model.insert(key, value);
                    } else if model.remove(&key).is_some() {
                        root = forest.remove(root, TreeKind::Catalog, &key).unwrap();
                    }
                }
                if !filling && random(2) == 0 {
                    forest.rewind(mark);
                    (root, model) = before;
                }

                assert_eq!(root.level >= 2, objects == 1500, "{context}");
                let found = records(&mut forest, &root);
                let expected: Vec<_> = model.clone().into_iter().collect();
                assert!(found == expected, "scan differs from the model: {context}");
                let blocks: u64 = model
                    .iter()
                    .filter(|(key, _)| key[8] == 3)
                    .map(|(_, extent)| u64::from(extent[8]))
                    .sum();
                assert_eq!(root.data_blocks, blocks, "{context}");
                // Encoding checks each draft's minimum and total against its records.
                materialize(&forest, &root, 600);
                // Lookups go through the draft fingers, which scans do not.
                for (key, value) in model.iter().step_by(7) {
                    let found = forest.lookup(&root, TreeKind::Catalog, key).unwrap();
                    assert_eq!(found.as_ref(), Some(value), "{context}");
                }
            }
            // Written pages must agree with the edges that name them.
            let (reference, writes) = materialize(&forest, &root, 600);
            drop(forest);
            device.media.borrow_mut().durable.extend(writes);
            base.catalog = reference;
            base.generation += 1;
            let mut forest = Forest::new(&mut device, &base).unwrap();
            let root = forest.root(base.catalog, TreeKind::Catalog).unwrap();
            let expected: Vec<_> = model.into_iter().collect();
            assert!(records(&mut forest, &root) == expected, "seed {seed}");
        }
    }

    /// In-place undo logging and draft fingers must preserve exact tree
    /// contents and `data_blocks` across inserts, same-length and variable-length
    /// overwrites, dead-byte compaction, removes, `remove_run_if`, splits,
    /// and `rewind`.
    #[test]
    fn in_place_undo_and_draft_fingers_rewind_exactly() {
        use std::collections::BTreeMap;

        let (mut device, base) = initial();
        let catalog_leaf = encode_leaf(
            base.catalog,
            &base.uuid,
            TreeKind::Catalog,
            &[],
            base.blocks,
        )
        .unwrap();
        device
            .media
            .borrow_mut()
            .durable
            .insert(base.catalog.block, catalog_leaf);
        let mut forest = Forest::new(&mut device, &base).unwrap();
        forest.enable_in_place_undo();
        let mut root = forest.root(base.catalog, TreeKind::Catalog).unwrap();
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        let make_inode = |size: u64| {
            let mut buf = vec![0u8; 128];
            buf[0] = 1;
            buf[8..16].copy_from_slice(&1u64.to_le_bytes());
            buf[16..24].copy_from_slice(&size.to_le_bytes());
            buf
        };
        let make_extent = |phys: u64, count: u32| {
            let mut buf = [0u8; 16];
            buf[..8].copy_from_slice(&phys.to_le_bytes());
            buf[8..12].copy_from_slice(&count.to_le_bytes());
            buf.to_vec()
        };
        let make_dirent = |target: u64, name: &[u8]| {
            let mut buf = Vec::with_capacity(12 + name.len());
            buf.extend_from_slice(&target.to_le_bytes());
            buf.push(1);
            buf.push(0);
            buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
            buf.extend_from_slice(name);
            buf
        };
        let inode_k = |id: u64| {
            let mut k = [0u8; 9];
            k[..8].copy_from_slice(&id.to_be_bytes());
            k[8] = 1;
            k.to_vec()
        };
        let extent_k = |id: u64, logical: u64| {
            let mut k = [0u8; 17];
            k[..8].copy_from_slice(&id.to_be_bytes());
            k[8] = 3;
            k[9..].copy_from_slice(&logical.to_be_bytes());
            k.to_vec()
        };
        let dirent_k = |parent: u64, name: &[u8]| {
            let mut k = Vec::with_capacity(9 + name.len());
            k.extend_from_slice(&parent.to_be_bytes());
            k.push(2);
            k.extend_from_slice(name);
            k
        };

        // Seed existing root entry into model.
        for (k, v) in forest.scan(&root, TreeKind::Catalog, &[], 64).unwrap() {
            model.insert(k, v);
        }

        // Build a multi-level draft tree.
        for id in 10..=260u64 {
            let name = format!("f{id:04}");
            let dk = dirent_k(1, name.as_bytes());
            let dv = make_dirent(id, name.as_bytes());
            root = forest.put(root, TreeKind::Catalog, &dk, &dv).unwrap();
            model.insert(dk, dv);

            let ik = inode_k(id);
            let iv = make_inode(4096);
            root = forest.put(root, TreeKind::Catalog, &ik, &iv).unwrap();
            model.insert(ik, iv);

            let ek = extent_k(id, 0);
            let ev = make_extent(1000 + id * 4, 2);
            root = forest.put(root, TreeKind::Catalog, &ek, &ev).unwrap();
            model.insert(ek, ev);
        }

        let before_root = root.clone();
        let before_blocks = root.data_blocks;
        let mark = forest.mark();

        // Warm draft fingers across several leaves.
        assert!(
            forest
                .lookup(&root, TreeKind::Catalog, &inode_k(10))
                .unwrap()
                .is_some()
        );
        assert!(
            forest
                .lookup(&root, TreeKind::Catalog, &inode_k(260))
                .unwrap()
                .is_some()
        );
        assert!(
            forest
                .lookup(&root, TreeKind::Catalog, &dirent_k(1, b"f0100"))
                .unwrap()
                .is_some()
        );

        // 1. Same-length in-place overwrite (SavedValue::Inline).
        root = forest
            .put(root, TreeKind::Catalog, &inode_k(10), &make_inode(8192))
            .unwrap();
        // 2. Repeated variable-length overwrites to force dead > BLOCK_BYTES compaction.
        let compact_key = dirent_k(1, b"f0100");
        for round in 0..80usize {
            let name = format!("f0100_{}", "x".repeat((round % 40) + 20));
            let val = make_dirent(100, name.as_bytes());
            root = forest
                .put(root, TreeKind::Catalog, &compact_key, &val)
                .unwrap();
        }
        // 3. Rightmost append via draft finger + extent update.
        root = forest
            .put(root, TreeKind::Catalog, &inode_k(500), &make_inode(4096))
            .unwrap();
        root = forest
            .put(
                root,
                TreeKind::Catalog,
                &extent_k(500, 0),
                &make_extent(5000, 3),
            )
            .unwrap();
        // 4. Remove single dirent via draft finger.
        root = forest
            .remove(root, TreeKind::Catalog, &dirent_k(1, b"f0101"))
            .unwrap();
        // 5. remove_run_if Rejected then Removed (with data_blocks change).
        let mut low = [0u8; 9];
        low[..8].copy_from_slice(&50u64.to_be_bytes());
        low[8] = 1;
        let mut high = low;
        high[8] = 5;
        assert!(matches!(
            forest
                .remove_run_if(&root, TreeKind::Catalog, &low, &high, |_, _| Ok(false))
                .unwrap(),
            RunOutcome::Rejected
        ));
        match forest
            .remove_run_if(&root, TreeKind::Catalog, &low, &high, |_, _| Ok(true))
            .unwrap()
        {
            RunOutcome::Removed(next) => root = next,
            _ => panic!("expected single-leaf remove_run_if to remove object 50"),
        }
        // 6. Trigger leaf splits with many inserts.
        for id in 600..=750u64 {
            root = forest
                .put(root, TreeKind::Catalog, &inode_k(id), &make_inode(id))
                .unwrap();
        }
        assert_ne!(root.data_blocks, before_blocks);

        // Rewind must restore every key, value, and data_blocks exactly.
        forest.rewind(mark);
        let restored = before_root;
        assert_eq!(restored.data_blocks, before_blocks);
        for (k, expected) in &model {
            let actual = forest.lookup(&restored, TreeKind::Catalog, k).unwrap();
            assert_eq!(actual.as_deref(), Some(expected.as_slice()));
        }
        assert!(
            forest
                .lookup(&restored, TreeKind::Catalog, &inode_k(500))
                .unwrap()
                .is_none()
        );
        assert!(
            forest
                .lookup(&restored, TreeKind::Catalog, &inode_k(700))
                .unwrap()
                .is_none()
        );

        // Subsequent mutations and encoding must succeed with unique draft owners.
        let after = forest
            .put(restored, TreeKind::Catalog, &inode_k(501), &make_inode(123))
            .unwrap();
        let ids = forest.draft_ids(std::slice::from_ref(&after)).unwrap();
        let assignments: BTreeMap<_, _> = ids
            .into_iter()
            .enumerate()
            .map(|(i, id)| (id, 600 + i as u64))
            .collect();
        forest.encode(&assignments).unwrap();
    }
}
