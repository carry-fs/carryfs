//! Independent read-only traversal and allocation reconciliation.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::BuildHasherDefault;
use std::sync::Arc;

use crate::format::{
    BLOCK_BYTES, EXTENT_UNWRITTEN, Page, Root, TreeKind, TreeRef, all_zero, checksum_slot,
    extra_links, link_hash,
};
use crate::tree::{PageHasher, tree_ref, u64_be, u64_le};
use crate::{BlockDevice, Error, Result};
use carryfs_ondisk::format::decode_page as decode_page_view;

// A 32 MiB ownership bitmap covers 1 TiB, so volumes up to that size need one
// forest pass and 32 TiB needs 32.
const WINDOW_BLOCKS: u64 = 1 << 28;
const GROUP: u64 = 16_384;
// One catalog pass and a one MiB bitmap per window of object IDs.
const LINK_WINDOW: u64 = 8_388_608;
const LINK_REASON: &str = "linked inode's directory entries do not match its links";

/// Entry targets and linked inodes in one window of object IDs. A bit per ID
/// counts distinct targets, which must equal the linked inodes. A target's
/// later entries and its inode's extra links meet in one wrapping sum of
/// `link_hash`, which a miscounted object cannot balance.
struct Links {
    window: std::ops::Range<u64>,
    targets: Vec<u8>,
    distinct: u64,
    linked: u64,
    repeated: u128,
    extra: u128,
}

impl Links {
    fn new(window: std::ops::Range<u64>) -> Self {
        let bytes = (window.end - window.start).div_ceil(8) as usize;
        Self {
            window,
            targets: vec![0; bytes],
            distinct: 0,
            linked: 0,
            repeated: 0,
            extra: 0,
        }
    }

    /// Count an entry naming `target`; true when it repeats an earlier one.
    fn entry(&mut self, target: u64) -> bool {
        if !self.window.contains(&target) {
            return false;
        }
        let bit = target - self.window.start;
        let byte = &mut self.targets[(bit / 8) as usize];
        if *byte & (1 << (bit % 8)) == 0 {
            *byte |= 1 << (bit % 8);
            self.distinct += 1;
            false
        } else {
            self.repeated = self.repeated.wrapping_add(link_hash(target));
            true
        }
    }

    /// Count a linked non-root inode.
    fn inode(&mut self, owner: u64, inode: &[u8]) {
        if !self.window.contains(&owner) {
            return;
        }
        self.linked += 1;
        let weight = link_hash(owner).wrapping_mul(u128::from(extra_links(inode)));
        self.extra = self.extra.wrapping_add(weight);
    }

    fn has_entry(&self, object: u64) -> bool {
        let bit = object - self.window.start;
        self.targets[(bit / 8) as usize] & (1 << (bit % 8)) != 0
    }

    fn balanced(&self) -> bool {
        self.distinct == self.linked && self.repeated == self.extra
    }
}

/// Counts from a complete structural check. File data checksums require scrub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckSummary {
    /// Reachable metadata pages, including detached trees.
    pub metadata_pages: u64,
    /// Blocks in live and detached extents.
    pub data_blocks: u64,
    /// Inodes in the live catalog, including orphans.
    pub objects: u64,
    /// Free nonreserved blocks reconciled with ownership.
    pub free_blocks: u64,
    /// Files whose checksum-unit enumeration finished; zero for structural checks.
    pub inspected_files: u64,
    /// Backed 64 KiB units successfully verified; zero for structural checks.
    pub verified_units: u64,
    /// Backed units that could not be read or verified.
    pub unreadable_ranges: u64,
}

struct Summary {
    first: Vec<u8>,
    last: Vec<u8>,
    data: u64,
}

#[derive(Clone, Copy)]
struct Position {
    reference: TreeRef,
    kind: TreeKind,
    parent_generation: u64,
    level: Option<u8>,
}

#[inline(always)]
fn fast_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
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

/// Compact decoded page cached for point lookups: holds the raw 4 KiB page and
/// a small offset table instead of allocating two `Vec<u8>`s per record.
struct LookupPage {
    level: u8,
    data_blocks: u64,
    bytes: Box<[u8; BLOCK_BYTES]>,
    /// `(key_offset, key_len, value_len)` inside `bytes`.
    spans: Vec<(u16, u16, u16)>,
}

impl LookupPage {
    fn from_page(page: Page, position: Position, root: &Root) -> Result<Self> {
        let view = decode_page_view(
            &page.0[..],
            position.reference,
            &root.uuid,
            position.kind,
            position.parent_generation,
            position.level,
            root.blocks,
        )
        .map_err(|error| Error::from(error).at_block(position.reference.block))?;
        let base = page.0.as_ptr() as usize;
        let mut spans = Vec::with_capacity(view.len());
        for (key, value) in view.records() {
            let key_off = (key.as_ptr() as usize - base) as u16;
            spans.push((key_off, key.len() as u16, value.len() as u16));
        }
        let level = view.level;
        let data_blocks = view.data_blocks;
        Ok(Self {
            level,
            data_blocks,
            bytes: page.0,
            spans,
        })
    }

    #[inline(always)]
    fn record(&self, index: usize) -> (&[u8], &[u8]) {
        let (off, klen, vlen) = self.spans[index];
        let start = usize::from(off);
        let mid = start + usize::from(klen);
        (
            &self.bytes[start..mid],
            &self.bytes[mid..mid + usize::from(vlen)],
        )
    }

    #[inline(always)]
    fn key(&self, index: usize) -> &[u8] {
        let (off, klen, _) = self.spans[index];
        let start = usize::from(off);
        &self.bytes[start..start + usize::from(klen)]
    }

    #[inline]
    fn partition_point_le(&self, key: &[u8]) -> usize {
        self.spans.partition_point(|&(off, klen, _)| {
            let start = usize::from(off);
            fast_cmp(&self.bytes[start..start + usize::from(klen)], key).is_le()
        })
    }
}

struct Reader<'a, D> {
    device: &'a mut D,
    root: &'a Root,
    // Pages this check's point lookups already decoded, keyed by everything
    // the decode validated. The check holds the device, so bytes cannot change.
    lookups: HashMap<LookupKey, Arc<LookupPage>, BuildHasherDefault<PageHasher>>,
    // Last catalog leaf hit by a point lookup: sequential dirent -> inode
    // checks usually land in the same leaf without touching branches or `lookups`.
    catalog_finger: Option<Arc<LookupPage>>,
    // Memoized check of whether the cleanup tree contains any kind-3 orphan
    // marker at all, skipping per-inode cleanup tree lookups on clean volumes.
    cleanup_has_orphans: Option<bool>,
    // Pages point lookups read that the walk has not reached yet: a directory
    // entry looks up its child's inode, which sits in a later leaf. Storing
    // the validated `LookupPage` alongside its `LookupKey` avoids both a 4 KiB
    // page clone and a second decode when the walk reaches the same position.
    ahead: HashMap<u64, (LookupKey, Arc<LookupPage>)>,
    ahead_order: VecDeque<u64>,
    // Directories whose parent chain this check has followed to the root
    // without a cycle, so later walks stop at them.
    rooted: HashSet<u64>,
    // Where a writable open keeps the catalog leaves this check verified.
    keep: Option<&'a mut crate::tree::Cache>,
}

type LookupKey = (u64, u64, TreeKind, u64, Option<u8>);
/// A record borrowed from the visited leaf or copied from a lookup.
type Nearby<'r> = (Cow<'r, [u8]>, Cow<'r, [u8]>);
const LOOKUP_PAGES: usize = 1024;
// Keep up to 4 MiB of page data. The walk rereads pages evicted before it
// reaches them.
const AHEAD_PAGES: usize = 1024;
// Bound the ancestor memo. Once full, uncached parent chains are still checked,
// but repeated walks can be quadratic.
const ROOTED_DIRECTORIES: usize = 1 << 20;

type Visitor<'a, D> = dyn FnMut(&mut Reader<'_, D>, u64, u8, &[(&[u8], &[u8])]) -> Result<()> + 'a;

impl<'a, D: BlockDevice> Reader<'a, D> {
    fn new(device: &'a mut D, root: &'a Root) -> Self {
        Self {
            device,
            root,
            lookups: HashMap::default(),
            catalog_finger: None,
            cleanup_has_orphans: None,
            ahead: HashMap::new(),
            ahead_order: VecDeque::new(),
            rooted: HashSet::new(),
            keep: None,
        }
    }

    fn position(&self, reference: TreeRef, kind: TreeKind) -> Position {
        Position {
            reference,
            kind,
            parent_generation: self.root.generation,
            level: None,
        }
    }

    fn lookup_key(position: Position) -> LookupKey {
        (
            position.reference.block,
            position.reference.generation,
            position.kind,
            position.parent_generation,
            position.level,
        )
    }

    fn read_into(&mut self, position: Position, buf: &mut [u8; BLOCK_BYTES]) -> Result<()> {
        let reference = position.reference;
        if reference.block < 512 || reference.block >= self.root.blocks - 512 {
            return Err(Error::Corrupt("out-of-range tree page").at_block(reference.block));
        }
        let offset = reference
            .block
            .checked_mul(BLOCK_BYTES as u64)
            .ok_or(Error::Corrupt("tree offset overflow"))?;
        if let Some((_, page)) = self.ahead.remove(&reference.block) {
            buf.copy_from_slice(&page.bytes[..]);
            return Ok(());
        }
        self.device.read_exact_at(offset, &mut buf[..])
    }

    fn read_lookup_page(&mut self, position: Position) -> Result<Page> {
        let reference = position.reference;
        if reference.block < 512 || reference.block >= self.root.blocks - 512 {
            return Err(Error::Corrupt("out-of-range tree page").at_block(reference.block));
        }
        let offset = reference
            .block
            .checked_mul(BLOCK_BYTES as u64)
            .ok_or(Error::Corrupt("tree offset overflow"))?;
        let mut page = Page(Box::new([0; BLOCK_BYTES]));
        self.device.read_exact_at(offset, &mut page.0[..])?;
        Ok(page)
    }

    /// Hint the device about an internal page's children, which the walk
    /// reads next, in runs of adjacent blocks. Out-of-range children are left
    /// for `read` to report.
    fn prefetch_children(&mut self, records: &[(&[u8], &[u8])]) -> Result<()> {
        let mut run: Option<(u64, u64)> = None;
        for (_, value) in records {
            let block = tree_ref(value)?.block;
            if block < 512 || block >= self.root.blocks - 512 {
                continue;
            }
            run = match run {
                Some((first, count)) if first + count == block => Some((first, count + 1)),
                Some(done) => {
                    self.hint(done)?;
                    Some((block, 1))
                }
                None => Some((block, 1)),
            };
        }
        match run {
            Some(done) => self.hint(done),
            None => Ok(()),
        }
    }

    fn hint(&mut self, (first, count): (u64, u64)) -> Result<()> {
        let bytes = BLOCK_BYTES as u64;
        let len = usize::try_from(count * bytes).map_err(|_| Error::Corrupt("tree run length"))?;
        self.device.prefetch_metadata(first * bytes, len)
    }

    fn walk(
        &mut self,
        position: Position,
        visits: &mut u64,
        visitor: &mut Visitor<'_, D>,
    ) -> Result<Summary> {
        *visits = visits
            .checked_add(1)
            .ok_or(Error::Corrupt("tree visit overflow"))?;
        if *visits > self.root.blocks - 1024 {
            return Err(Error::Corrupt("tree visits exceed volume"));
        }
        let block = position.reference.block;
        let lookup_key = Self::lookup_key(position);
        // Reuse a page already read and validated by a prior point lookup at
        // the exact same `(block, generation, kind, parent_generation, level)`.
        let cached =
            self.lookups
                .get(&lookup_key)
                .cloned()
                .or_else(|| match self.ahead.get(&block) {
                    Some((key, page)) if *key == lookup_key => {
                        let page = Arc::clone(page);
                        self.ahead.remove(&block);
                        Some(page)
                    }
                    _ => None,
                });
        if let Some(parsed) = cached {
            self.ahead.remove(&block);
            let mut records = Vec::with_capacity(parsed.spans.len());
            for index in 0..parsed.spans.len() {
                records.push(parsed.record(index));
            }
            return self.visit_walk_page(
                position,
                parsed.level,
                parsed.data_blocks,
                records,
                visits,
                visitor,
            );
        }
        let mut buf = [0u8; BLOCK_BYTES];
        self.read_into(position, &mut buf)?;
        let decoded = decode_page_view(
            &buf,
            position.reference,
            &self.root.uuid,
            position.kind,
            position.parent_generation,
            position.level,
            self.root.blocks,
        )
        .map_err(|error| Error::from(error).at_block(block))?;
        let mut records = Vec::with_capacity(decoded.len());
        records.extend(decoded.records());
        self.visit_walk_page(
            position,
            decoded.level,
            decoded.data_blocks,
            records,
            visits,
            visitor,
        )
    }

    fn visit_walk_page(
        &mut self,
        position: Position,
        level: u8,
        data_blocks: u64,
        records: Vec<(&[u8], &[u8])>,
        visits: &mut u64,
        visitor: &mut Visitor<'_, D>,
    ) -> Result<Summary> {
        let block = position.reference.block;
        let first = records
            .first()
            .map_or_else(Vec::new, |(key, _)| key.to_vec());
        let last = records
            .last()
            .map_or_else(Vec::new, |(key, _)| key.to_vec());
        visitor(self, block, level, &records).map_err(|error| error.at_block(block))?;
        if level == 0 {
            if records.is_empty() && position.level.is_some() {
                return Err(Error::Corrupt("empty non-root leaf").at_block(block));
            }
            if let Some(cache) = self.keep.as_deref_mut() {
                cache.keep_checked_leaf(
                    position.reference,
                    position.kind,
                    &records,
                    data_blocks,
                )?;
            }
            return Ok(Summary {
                first,
                last,
                data: data_blocks,
            });
        }
        self.prefetch_children(&records)?;
        let mut previous = Vec::new();
        let mut total = 0u64;
        for (key, value) in records {
            let child = self.walk(
                Position {
                    reference: tree_ref(value)?,
                    kind: position.kind,
                    parent_generation: position.reference.generation,
                    level: Some(level - 1),
                },
                visits,
                visitor,
            )?;
            if child.first != key || (!previous.is_empty() && previous >= child.first) {
                return Err(Error::Corrupt("child minimum or range mismatch").at_block(block));
            }
            total = total
                .checked_add(child.data)
                .ok_or(Error::Corrupt("subtree total overflow"))?;
            previous = child.last;
        }
        if total != data_blocks {
            return Err(Error::Corrupt("subtree total mismatch").at_block(block));
        }
        Ok(Summary {
            first,
            last: previous,
            data: total,
        })
    }

    fn lookup_with<T>(
        &mut self,
        kind: TreeKind,
        key: &[u8],
        floor: bool,
        read: impl FnOnce(&[u8], &[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        if kind == TreeKind::Catalog
            && !floor
            && let Some(page) = &self.catalog_finger
            && let Some(last) = page.spans.len().checked_sub(1)
            && fast_cmp(page.key(0), key).is_le()
            && fast_cmp(key, page.key(last)).is_le()
        {
            let at = page.partition_point_le(key);
            if let Some(index) = at.checked_sub(1) {
                let (candidate, value) = page.record(index);
                if candidate == key {
                    return Ok(Some(read(candidate, value)?));
                }
            }
            return Ok(None);
        }
        let reference = match kind {
            TreeKind::Catalog => self.root.catalog,
            TreeKind::Allocation => self.root.allocation,
            TreeKind::Cleanup => self.root.cleanup,
            TreeKind::Workspace => {
                return Err(Error::InvalidInput("workspace requires the bank reader"));
            }
        };
        let mut position = self.position(reference, kind);
        for _ in 0..8 {
            let page = self.lookup_page(position)?;
            let at = page.partition_point_le(key);
            if page.level == 0 {
                if kind == TreeKind::Catalog {
                    self.catalog_finger = Some(Arc::clone(&page));
                }
                let Some(index) = at.checked_sub(1) else {
                    return Ok(None);
                };
                let (candidate, value) = page.record(index);
                if floor || candidate == key {
                    return Ok(Some(read(candidate, value)?));
                }
                return Ok(None);
            }
            if at == 0 {
                return Ok(None);
            }
            let (_, value) = page.record(at - 1);
            position = Position {
                reference: tree_ref(value)?,
                kind,
                parent_generation: position.reference.generation,
                level: Some(page.level - 1),
            };
        }
        Err(Error::Corrupt("lookup exceeds maximum tree depth"))
    }

    fn lookup_page(&mut self, position: Position) -> Result<Arc<LookupPage>> {
        let key = Self::lookup_key(position);
        if let Some(parsed) = self.lookups.get(&key) {
            return Ok(Arc::clone(parsed));
        }
        let page = self.read_lookup_page(position)?;
        let parsed = Arc::new(LookupPage::from_page(page, position, self.root)?);
        if self.ahead_order.len() == AHEAD_PAGES
            && let Some(oldest) = self.ahead_order.pop_front()
        {
            self.ahead.remove(&oldest);
        }
        if self
            .ahead
            .insert(position.reference.block, (key, Arc::clone(&parsed)))
            .is_none()
        {
            self.ahead_order.push_back(position.reference.block);
        }
        // Drop the memo at the page limit to bound memory without tracking recency.
        if self.lookups.len() >= LOOKUP_PAGES {
            self.lookups.clear();
        }
        self.lookups.insert(key, Arc::clone(&parsed));
        Ok(parsed)
    }

    /// Whether the cleanup tree contains any kind-3 orphan marker. Checked once
    /// by descending to the rightmost cleanup leaf (kinds are sorted 1 < 2 < 3).
    fn cleanup_has_orphans(&mut self) -> Result<bool> {
        if let Some(has) = self.cleanup_has_orphans {
            return Ok(has);
        }
        let mut position = self.position(self.root.cleanup, TreeKind::Cleanup);
        for _ in 0..8 {
            let page = self.lookup_page(position)?;
            let Some(last) = page.spans.len().checked_sub(1) else {
                self.cleanup_has_orphans = Some(false);
                return Ok(false);
            };
            if page.level == 0 {
                let has = page.key(last).first().copied() == Some(3);
                self.cleanup_has_orphans = Some(has);
                return Ok(has);
            }
            let (_, value) = page.record(last);
            position = Position {
                reference: tree_ref(value)?,
                kind: TreeKind::Cleanup,
                parent_generation: position.reference.generation,
                level: Some(page.level - 1),
            };
        }
        Err(Error::Corrupt("cleanup lookup exceeds maximum tree depth"))
    }

    fn inode_with<T>(&mut self, owner: u64, read: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
        self.lookup_with(
            TreeKind::Catalog,
            &catalog_key9(owner, 1),
            false,
            |_, value| read(value),
        )?
        .ok_or(Error::Corrupt("missing inode"))
    }

    fn parent(&mut self, owner: u64) -> Result<u64> {
        self.inode_with(owner, |inode| {
            if inode[0] != 2 || inode[1] != 0 {
                return Err(Error::Corrupt("linked ancestor is not a linked directory"));
            }
            u64_le(&inode[8..16])
        })
    }

    // Follow parents from `parent` to the root or to a directory already proven
    // to reach it. A parent seen twice on one walk is a cycle. The walk's path is
    // held while it runs, so memory for one walk grows with the chain it walks.
    fn ancestry(&mut self, parent: u64) -> Result<()> {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut current = parent;
        while current != 1 && !self.rooted.contains(&current) {
            if !seen.insert(current) {
                return Err(Error::Corrupt("directory parent cycle"));
            }
            path.push(current);
            current = self.parent(current)?;
        }
        let room = ROOTED_DIRECTORIES.saturating_sub(self.rooted.len());
        self.rooted.extend(path.into_iter().take(room));
        Ok(())
    }

    fn inode_link(&mut self, owner: u64, inode: &[u8]) -> Result<()> {
        let orphan = inode[1] & 1 != 0;
        let marker = if self.cleanup_has_orphans()? {
            self.lookup_with(TreeKind::Cleanup, &cleanup_key(3, owner), false, |_, _| {
                Ok(())
            })?
            .is_some()
        } else {
            false
        };
        if owner == 1 {
            if inode[0] != 2 || orphan || u64_le(&inode[8..16])? != 1 || marker {
                return Err(Error::Corrupt("invalid root directory"));
            }
            return Ok(());
        }
        if marker != orphan {
            return Err(Error::Corrupt("orphan marker mismatch"));
        }
        if orphan {
            return Ok(());
        }
        let parent = u64_le(&inode[8..16])?;
        // A non-directory's parent is only a hint; its entries prove it is
        // reachable.
        if inode[0] != 2 {
            return if parent < self.root.next_object {
                Ok(())
            } else {
                Err(Error::Corrupt("parent hint exceeds allocated IDs"))
            };
        }
        self.ancestry(parent)
    }

    // Forward validation proves each directory entry names a linked non-root
    // inode in a linked directory. One pass per window of object IDs balances
    // those entries against the inodes' links (see `Links`). The scan also
    // finds the next occupied window, skipping gaps in issued IDs.
    fn inverse_links(&mut self, start: u64, end: u64) -> Result<Option<u64>> {
        let mut links = Links::new(start..end);
        let mut next = None;
        self.walk(
            self.position(self.root.catalog, TreeKind::Catalog),
            &mut 0,
            &mut |_, _, level, records| {
                if level != 0 {
                    return Ok(());
                }
                for (key, value) in records {
                    let id = if key[8] == 1 {
                        let owner = u64_be(&key[..8])?;
                        if owner == 1 || value[1] & 1 != 0 {
                            continue;
                        }
                        links.inode(owner, value);
                        owner
                    } else if key[8] == 2 {
                        let target = u64_le(&value[..8])?;
                        links.entry(target);
                        target
                    } else {
                        continue;
                    };
                    if id >= end {
                        next = Some(next.map_or(id, |next: u64| next.min(id)));
                    }
                }
                Ok(())
            },
        )?;
        if links.balanced() {
            return Ok(next);
        }
        self.report_links(&links)
    }

    // Error path only: report the page of the first inode without an entry,
    // or else of the first inode whose repeated entries miss its extra links.
    fn report_links(&mut self, links: &Links) -> Result<Option<u64>> {
        self.walk(
            self.position(self.root.catalog, TreeKind::Catalog),
            &mut 0,
            &mut |_, page, level, records| {
                for (key, value) in records.iter().filter(|_| level == 0) {
                    let owner = u64_be(&key[..8])?;
                    if key[8] == 1
                        && owner != 1
                        && value[1] & 1 == 0
                        && links.window.contains(&owner)
                        && !links.has_entry(owner)
                    {
                        return Err(Error::Corrupt(LINK_REASON).at_block(page));
                    }
                }
                Ok(())
            },
        )?;
        // ponytail: one slot per object with extra links or a repeated entry,
        // held only on this error path.
        let mut seen = Links::new(links.window.clone());
        let mut miscount = std::collections::BTreeMap::<u64, i64>::new();
        self.walk(
            self.position(self.root.catalog, TreeKind::Catalog),
            &mut 0,
            &mut |_, _, level, records| {
                for (key, value) in records.iter().filter(|_| level == 0) {
                    let owner = u64_be(&key[..8])?;
                    if key[8] == 1 && owner != 1 && value[1] & 1 == 0 && extra_links(value) != 0 {
                        *miscount.entry(owner).or_default() -= i64::from(extra_links(value));
                    } else if key[8] == 2 {
                        let target = u64_le(&value[..8])?;
                        if seen.entry(target) {
                            *miscount.entry(target).or_default() += 1;
                        }
                    }
                }
                Ok(())
            },
        )?;
        let Some(culprit) = miscount
            .into_iter()
            .find(|(owner, count)| *count != 0 && links.window.contains(owner))
            .map(|(owner, _)| owner)
        else {
            return Err(Error::Corrupt(LINK_REASON));
        };
        let key = catalog_key9(culprit, 1);
        self.walk(
            self.position(self.root.catalog, TreeKind::Catalog),
            &mut 0,
            &mut |_, page, level, records| {
                if level == 0 && records.iter().any(|(record, _)| *record == key.as_slice()) {
                    return Err(Error::Corrupt(LINK_REASON).at_block(page));
                }
                Ok(())
            },
        )?;
        Err(Error::Corrupt(LINK_REASON))
    }

    /// `lookup` in the catalog, answered from the leaf being visited when its
    /// key range holds `key`. The walk rejects overlapping leaf ranges, so the
    /// record can be nowhere else. A file's extents and checksum groups are
    /// neighbours, so most of their cross-checks need no descent and no copy.
    fn nearby<'r>(
        &mut self,
        leaf: &[(&'r [u8], &'r [u8])],
        key: &[u8],
        floor: bool,
        hint_idx: usize,
    ) -> Result<Option<Nearby<'r>>> {
        // Fast neighbor check: a file's extent and checksum group are usually
        // immediately adjacent records (`hint_idx`, `hint_idx + 1`, `hint_idx - 1`).
        if !floor {
            if let Some(&(k, v)) = leaf.get(hint_idx + 1)
                && k == key
            {
                return Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))));
            }
        } else {
            if let Some(&(k, v)) = leaf.get(hint_idx)
                && k == key
            {
                return Ok(Some((Cow::Borrowed(k), Cow::Borrowed(v))));
            }
            if hint_idx > 0 {
                let (pk, pv) = leaf[hint_idx - 1];
                if fast_cmp(pk, key).is_le() && fast_cmp(leaf[hint_idx].0, key).is_gt() {
                    return Ok(Some((Cow::Borrowed(pk), Cow::Borrowed(pv))));
                }
            }
        }
        if let (Some(first), Some(last)) = (leaf.first(), leaf.last())
            && fast_cmp(first.0, key).is_le()
            && fast_cmp(key, last.0).is_le()
        {
            let at = leaf.partition_point(|(candidate, _)| fast_cmp(candidate, key).is_le());
            return Ok(at
                .checked_sub(1)
                .and_then(|index| leaf.get(index))
                .filter(|(candidate, _)| floor || *candidate == key)
                .map(|(key, value)| (Cow::Borrowed(*key), Cow::Borrowed(*value))));
        }
        self.lookup_with(TreeKind::Catalog, key, floor, |k, v| {
            Ok((Cow::Owned(k.to_vec()), Cow::Owned(v.to_vec())))
        })
    }

    fn checksums_for_extent(
        &mut self,
        leaf: &[(&[u8], &[u8])],
        owner: u64,
        logical: u64,
        count: u64,
        hint_idx: usize,
    ) -> Result<()> {
        let first = logical / 16;
        let last = (logical + count - 1) / 16;
        for group in first / 256..=last / 256 {
            let (_, value) = self
                .nearby(leaf, &catalog_key17(owner, 4, group), false, hint_idx)?
                .ok_or(Error::Corrupt("backed range has no checksum group"))?;
            for unit in first.max(group * 256)..=last.min(group * 256 + 255) {
                if checksum_slot(&value, (unit % 256) as usize)?.is_none() {
                    return Err(Error::Corrupt("backed range has no checksum"));
                }
            }
        }
        Ok(())
    }

    /// `held` is the last extent found, as its first block and its end. The
    /// walk rejects overlapping extents, so the one that backed the previous
    /// unit backs every block up to its end without another lookup.
    fn backed_unit(
        &mut self,
        leaf: &[(&[u8], &[u8])],
        owner: u64,
        unit: u64,
        size: u64,
        held: &mut Option<(u64, u64)>,
        hint_idx: usize,
    ) -> Result<()> {
        let mut block = unit
            .checked_mul(16)
            .ok_or(Error::Corrupt("checksum unit overflow"))?;
        let end = (block + 16).min(size.div_ceil(4096));
        while block < end {
            if let Some((start, next)) = *held
                && (start..next).contains(&block)
            {
                block = next.min(end);
                continue;
            }
            let (key, value) = self
                .nearby(leaf, &catalog_key17(owner, 3, block), true, hint_idx)?
                .ok_or(Error::Corrupt("checksum refers to a hole"))?;
            if key.len() != 17 || key[8] != 3 || u64_be(&key[..8])? != owner {
                return Err(Error::Corrupt("checksum refers to a hole"));
            }
            let start = u64_be(&key[9..])?;
            let count = u64::from(u32::from_le_bytes(
                value[8..12]
                    .try_into()
                    .map_err(|_| Error::Corrupt("extent count"))?,
            ));
            let next = start
                .checked_add(count)
                .ok_or(Error::Corrupt("extent end overflow"))?;
            if next <= block {
                return Err(Error::Corrupt("partially backed checksum unit"));
            }
            *held = Some((start, next));
            block = next.min(end);
        }
        Ok(())
    }

    fn catalog(&mut self) -> Result<u64> {
        self.catalog_with_ownership(None, &mut 0)
    }

    fn catalog_with_ownership(
        &mut self,
        mut ownership: Option<&mut Ownership>,
        visits: &mut u64,
    ) -> Result<u64> {
        let mut state: Option<Object> = None;
        let mut count = 0;
        // While every issued ID fits one link window, this walk also does the
        // inverse-link pass, saving a second walk of the catalog.
        let fused = self.root.next_object <= LINK_WINDOW;
        let mut links = Links::new(0..if fused { self.root.next_object } else { 0 });
        self.walk(
            self.position(self.root.catalog, TreeKind::Catalog),
            visits,
            &mut |reader, page, level, records| {
                if let Some(own) = ownership.as_deref_mut() {
                    own.page(page, reader.root.blocks)?;
                }
                if level != 0 {
                    return Ok(());
                }
                for (rec_idx, (key, value)) in records.iter().enumerate() {
                    let owner = u64_be(&key[..8])?;
                    if owner >= reader.root.next_object {
                        return Err(
                            Error::Corrupt("catalog object exceeds allocated IDs").at_block(page)
                        );
                    }
                    if state.as_ref().is_none_or(|state| state.owner != owner) {
                        if let Some(state) = state.take() {
                            state.finish().map_err(|error| error.at_block(page))?;
                        }
                        if key[8] != 1 {
                            return Err(
                                Error::Corrupt("catalog object has no inode").at_block(page)
                            );
                        }
                        reader
                            .inode_link(owner, value)
                            .map_err(|error| error.at_block(page))?;
                        state = Some(Object {
                            owner,
                            kind: value[0],
                            orphan: value[1] & 1 != 0,
                            size: u64_le(&value[16..24])?,
                            expected_blocks: u64_le(&value[24..32])?,
                            expected_children: u64_le(&value[32..40])?,
                            children: 0,
                            blocks: 0,
                            end: 0,
                        });
                        count += 1;
                        if owner != 1 && value[1] & 1 == 0 {
                            links.inode(owner, value);
                        }
                    }
                    let state = state
                        .as_mut()
                        .ok_or(Error::Corrupt("missing catalog state"))?;
                    match key[8] {
                        1 => {}
                        2 => {
                            if state.kind != 2 {
                                return Err(Error::Corrupt("non-directory has directory entries")
                                    .at_block(page));
                            }
                            if state.orphan {
                                return Err(
                                    Error::Corrupt("orphaned directory has entries").at_block(page)
                                );
                            }
                            crate::name::validate_disk_name(&value[12..], &key[9..])
                                .map_err(|error| error.at_block(page))?;
                            let target = u64_le(&value[..8])?;
                            if target == 1 || target >= reader.root.next_object {
                                return Err(
                                    Error::Corrupt("invalid directory target").at_block(page)
                                );
                            }
                            let expected_kind = value[8];
                            reader.inode_with(target, |target_inode| {
                                // Only a directory has one entry, matching its parent.
                                if target_inode[0] != expected_kind
                                    || target_inode[1] & 1 != 0
                                    || (target_inode[0] == 2
                                        && u64_le(&target_inode[8..16])? != owner)
                                {
                                    return Err(Error::Corrupt(
                                        "directory target type or parent mismatch",
                                    ));
                                }
                                Ok(())
                            })?;
                            links.entry(target);
                            state.children += 1;
                        }
                        3 => {
                            if state.kind != 1 {
                                return Err(Error::Corrupt("non-file has extents").at_block(page));
                            }
                            let physical = u64_le(&value[..8])?;
                            let logical = u64_be(&key[9..])?;
                            let extent_count = u64::from(u32::from_le_bytes(
                                value[8..12]
                                    .try_into()
                                    .map_err(|_| Error::Corrupt("extent count"))?,
                            ));
                            if let Some(own) = ownership.as_deref_mut() {
                                own.data(physical, extent_count, reader.root.blocks, page)?;
                            }
                            let size = state.size;
                            let unwritten = u32::from_le_bytes(
                                value[12..16]
                                    .try_into()
                                    .map_err(|_| Error::Corrupt("extent flags"))?,
                            ) & EXTENT_UNWRITTEN
                                != 0;
                            if logical < state.end
                                || (!unwritten && logical + extent_count > size.div_ceil(4096))
                            {
                                return Err(Error::Corrupt(
                                    "extent overlap, gap inside unit, or EOF overrun",
                                )
                                .at_block(page));
                            }
                            state.end = logical + extent_count;
                            state.blocks = state
                                .blocks
                                .checked_add(extent_count)
                                .ok_or(Error::Corrupt("inode allocation overflow"))?;
                            if !unwritten {
                                reader.checksums_for_extent(
                                    records,
                                    owner,
                                    logical,
                                    extent_count,
                                    rec_idx,
                                )?;
                                let mut held = None;
                                for unit in logical / 16..(logical + extent_count).div_ceil(16) {
                                    reader.backed_unit(
                                        records, owner, unit, size, &mut held, rec_idx,
                                    )?;
                                }
                            }
                        }
                        4 => {
                            if state.kind != 1 {
                                return Err(Error::Corrupt("non-file has checksums").at_block(page));
                            }
                            let group = u64_be(&key[9..])?;
                            let size = state.size;
                            let present = value
                                .get(..32)
                                .ok_or(Error::Corrupt("checksum group slot"))?;
                            let mut held = None;
                            for (byte_idx, &byte) in present.iter().enumerate() {
                                let mut mask = byte;
                                while mask != 0 {
                                    let bit = mask.trailing_zeros() as u64;
                                    mask &= mask - 1;
                                    let slot = (byte_idx as u64) * 8 + bit;
                                    let unit = group
                                        .checked_mul(256)
                                        .and_then(|first| first.checked_add(slot))
                                        .ok_or(Error::Corrupt("checksum unit overflow"))?;
                                    if unit.checked_mul(65_536).is_none_or(|start| start >= size) {
                                        return Err(
                                            Error::Corrupt("checksum past EOF").at_block(page)
                                        );
                                    }
                                    reader.backed_unit(
                                        records, owner, unit, size, &mut held, rec_idx,
                                    )?;
                                }
                            }
                        }
                        _ => return Err(Error::Corrupt("unknown catalog kind").at_block(page)),
                    }
                }
                Ok(())
            },
        )?;
        let state = state.ok_or(Error::Corrupt("catalog is empty"))?;
        state.finish()?;
        self.inode_with(1, |_| Ok(()))?;
        if fused {
            return if links.balanced() {
                Ok(count)
            } else {
                self.report_links(&links).map(|_| count)
            };
        }
        let mut start = 0;
        loop {
            let end = (start + LINK_WINDOW).min(self.root.next_object);
            let Some(next) = self.inverse_links(start, end)? else {
                break;
            };
            start = next / LINK_WINDOW * LINK_WINDOW;
        }
        Ok(count)
    }
}

struct Object {
    owner: u64,
    kind: u8,
    orphan: bool,
    size: u64,
    expected_blocks: u64,
    expected_children: u64,
    children: u64,
    blocks: u64,
    end: u64,
}

impl Object {
    fn finish(self) -> Result<()> {
        if self.children != self.expected_children || self.blocks != self.expected_blocks {
            return Err(Error::Corrupt("inode child or allocation count mismatch"));
        }
        Ok(())
    }
}

#[inline(always)]
fn catalog_key9(owner: u64, kind: u8) -> [u8; 9] {
    let mut key = [0u8; 9];
    key[..8].copy_from_slice(&owner.to_be_bytes());
    key[8] = kind;
    key
}

#[inline(always)]
fn catalog_key17(owner: u64, kind: u8, suffix: u64) -> [u8; 17] {
    let mut key = [0u8; 17];
    key[..8].copy_from_slice(&owner.to_be_bytes());
    key[8] = kind;
    key[9..17].copy_from_slice(&suffix.to_be_bytes());
    key
}

#[cfg(test)]
fn catalog_key(owner: u64, kind: u8, suffix: Option<u64>) -> Vec<u8> {
    let mut key = Vec::with_capacity(if suffix.is_some() { 17 } else { 9 });
    key.extend_from_slice(&owner.to_be_bytes());
    key.push(kind);
    if let Some(suffix) = suffix {
        key.extend_from_slice(&suffix.to_be_bytes());
    }
    key
}

fn cleanup_key(kind: u8, id: u64) -> [u8; 9] {
    let mut key = [0; 9];
    key[0] = kind;
    key[1..].copy_from_slice(&id.to_be_bytes());
    key
}

struct Ownership {
    start: u64,
    end: u64,
    bits: Vec<u8>,
    ranges: Option<Vec<(u64, u64, u64)>>,
    ranges_full: bool,
    count: u64,
    pages: u64,
    data: u64,
}

impl Ownership {
    fn page(&mut self, block: u64, blocks: u64) -> Result<()> {
        self.pages = self
            .pages
            .checked_add(1)
            .filter(|pages| *pages <= blocks - 1024)
            .ok_or(Error::Corrupt("forest pages exceed volume"))?;
        self.mark(block, 1, blocks, block)
    }

    fn data(&mut self, start: u64, count: u64, blocks: u64, source: u64) -> Result<()> {
        self.data = self
            .data
            .checked_add(count)
            .filter(|data| *data <= blocks - 1024)
            .ok_or(Error::Corrupt("forest extent totals exceed volume"))?;
        self.mark(start, count, blocks, source)
    }

    fn mark(&mut self, start: u64, count: u64, blocks: u64, source: u64) -> Result<()> {
        let end = start
            .checked_add(count)
            .ok_or(Error::Corrupt("ownership range overflow"))?;
        if count == 0 || start < 512 || end > blocks - 512 {
            return Err(Error::Corrupt("invalid ownership range").at_block(source));
        }
        if let Some(ranges) = &mut self.ranges {
            // Keep this path within the memory budget of the dense bitmap.
            const MAX_RANGES: usize = 1 << 20;
            if ranges.len() == MAX_RANGES || ranges.try_reserve(1).is_err() {
                self.ranges_full = true;
                return Err(Error::LimitExceeded);
            }
            ranges.push((start, end, source));
            self.count = self
                .count
                .checked_add(count)
                .ok_or(Error::Corrupt("ownership total overflow"))?;
            return Ok(());
        }
        let low = start.max(self.start);
        let high = end.min(self.end);
        if low >= high {
            return Ok(());
        }
        let first_bit = (low - self.start) as usize;
        let end_bit = (high - self.start) as usize;
        // Fast word-by-word marking when the range spans at least one aligned 64-bit word.
        let mut bit = first_bit;
        while bit < end_bit && (bit & 63) != 0 {
            let byte = &mut self.bits[bit / 8];
            let mask = 1u8 << (bit & 7);
            if *byte & mask != 0 {
                return Err(Error::Corrupt("block has multiple owners").at_block(source));
            }
            *byte |= mask;
            bit += 1;
        }
        while bit + 64 <= end_bit {
            let off = bit / 8;
            let word = u64::from_le_bytes(self.bits[off..off + 8].try_into().unwrap());
            if word != 0 {
                return Err(Error::Corrupt("block has multiple owners").at_block(source));
            }
            self.bits[off..off + 8].copy_from_slice(&u64::MAX.to_le_bytes());
            bit += 64;
        }
        while bit < end_bit {
            let byte = &mut self.bits[bit / 8];
            let mask = 1u8 << (bit & 7);
            if *byte & mask != 0 {
                return Err(Error::Corrupt("block has multiple owners").at_block(source));
            }
            *byte |= mask;
            bit += 1;
        }
        self.count += high - low;
        Ok(())
    }
}

pub(crate) fn validate(device: &mut impl BlockDevice, root: &Root) -> Result<CheckSummary> {
    validate_with_cache(device, root, None)
}

/// `validate` for a writable open, which keeps the catalog leaves it verified
/// in the volume's `cache`. A failed check leaves the cache to be dropped.
pub(crate) fn validate_keeping(
    device: &mut impl BlockDevice,
    root: &Root,
    cache: &mut crate::tree::Cache,
) -> Result<CheckSummary> {
    validate_with_cache(device, root, Some(cache))
}

fn validate_with_cache(
    device: &mut impl BlockDevice,
    root: &Root,
    keep: Option<&mut crate::tree::Cache>,
) -> Result<CheckSummary> {
    // Volumes up to 1 TiB fit in a single ownership window: fuse the catalog
    // ownership walk and semantic catalog walk into one pass so every catalog
    // page is read and verified once instead of twice.
    if root.blocks <= WINDOW_BLOCKS {
        return validate_single_window(device, root, keep);
    }
    let mut summary = validate_ownership(device, root)?;
    let mut reader = Reader::new(device, root);
    reader.keep = keep;
    summary.objects = reader.catalog()?;
    Ok(summary)
}

fn validate_single_window(
    device: &mut impl BlockDevice,
    root: &Root,
    keep: Option<&mut crate::tree::Cache>,
) -> Result<CheckSummary> {
    let workspace = crate::workspace::read(device, root)?;
    let mut reader = Reader::new(device, root);
    reader.keep = keep;
    let mut ownership = Ownership {
        start: 0,
        end: root.blocks,
        bits: vec![0; root.blocks.div_ceil(8) as usize],
        ranges: None,
        ranges_full: false,
        count: 0,
        pages: 0,
        data: 0,
    };
    for &block in &workspace {
        ownership.mark(block, 1, root.blocks, root.workspace.block)?;
    }
    let mut visits = 0;
    let objects = reader.catalog_with_ownership(Some(&mut ownership), &mut visits)?;
    // Walk allocation and cleanup ownership, then reconcile allocation bitmaps.
    walk_non_catalog_ownership(&mut reader, root, &mut visits, &mut ownership)?;
    reconcile_allocation_bitmaps(&mut reader, root, 0, root.blocks, &mut ownership.bits)?;
    if !all_zero(&ownership.bits) {
        return Err(Error::Corrupt(
            "owned block is free in an implicit allocation group",
        ));
    }
    let free_blocks = root
        .blocks
        .checked_sub(1024)
        .and_then(|count| count.checked_sub(ownership.count))
        .and_then(|count| count.checked_add(workspace.len() as u64))
        .ok_or(Error::Corrupt("ownership exceeds volume"))?;
    if free_blocks != root.free_blocks {
        return Err(Error::Corrupt("root free count disagrees with ownership"));
    }
    Ok(CheckSummary {
        metadata_pages: ownership.pages,
        data_blocks: ownership.data,
        objects,
        free_blocks,
        inspected_files: 0,
        verified_units: 0,
        unreadable_ranges: 0,
    })
}

fn reconcile_allocation_bitmaps(
    reader: &mut Reader<'_, impl BlockDevice>,
    root: &Root,
    start: u64,
    end: u64,
    bits: &mut [u8],
) -> Result<()> {
    reader.walk(
        reader.position(root.allocation, TreeKind::Allocation),
        &mut 0,
        &mut |_, page, level, records| {
            if level != 0 {
                return Ok(());
            }
            for (key, bitmap) in records {
                let group_start = u64_be(key)?
                    .checked_mul(GROUP)
                    .ok_or(Error::Corrupt("allocation group overflow"))?;
                if group_start >= end || group_start + GROUP <= start {
                    continue;
                }
                let from = group_start.max(start).max(512);
                let to = (group_start + GROUP).min(end).min(root.blocks - 512);
                if from >= to {
                    continue;
                }
                // Fast word-by-word reconciliation when window start is 64-block aligned.
                if start.is_multiple_of(64) && from.is_multiple_of(64) {
                    let mut block = from;
                    while block + 64 <= to {
                        let own_off = ((block - start) / 8) as usize;
                        let bmp_off = ((block - group_start) / 8) as usize;
                        let own_word =
                            u64::from_le_bytes(bits[own_off..own_off + 8].try_into().unwrap());
                        let bmp_word =
                            u64::from_le_bytes(bitmap[bmp_off..bmp_off + 8].try_into().unwrap());
                        if own_word != bmp_word {
                            return Err(Error::Corrupt(
                                "allocation bitmap disagrees with ownership",
                            )
                            .at_block(page));
                        }
                        bits[own_off..own_off + 8].fill(0);
                        block += 64;
                    }
                    for b in block..to {
                        let index = (b - start) as usize;
                        let set = bitmap[(b - group_start) as usize / 8] & (1 << (b % 8)) != 0;
                        let owned = bits[index / 8] & (1 << (index % 8)) != 0;
                        if set != owned {
                            return Err(Error::Corrupt(
                                "allocation bitmap disagrees with ownership",
                            )
                            .at_block(page));
                        }
                        bits[index / 8] &= !(1 << (index % 8));
                    }
                } else {
                    for block in from..to {
                        let index = (block - start) as usize;
                        let set =
                            bitmap[(block - group_start) as usize / 8] & (1 << (block % 8)) != 0;
                        let owned = bits[index / 8] & (1 << (index % 8)) != 0;
                        if set != owned {
                            return Err(Error::Corrupt(
                                "allocation bitmap disagrees with ownership",
                            )
                            .at_block(page));
                        }
                        bits[index / 8] &= !(1 << (index % 8));
                    }
                }
            }
            Ok(())
        },
    )?;
    Ok(())
}

// Reconcile every allocated block independently of namespace semantics. The
// foreground state-machine tests run this after each mutation and run the full
// check at phase boundaries. Production inspection always calls `validate`.
pub(crate) fn validate_ownership(
    device: &mut impl BlockDevice,
    root: &Root,
) -> Result<CheckSummary> {
    // Tests use small volumes; check the compact path agrees on every call.
    #[cfg(test)]
    {
        let compact = ownership_compact(device, root);
        let windowed = ownership_in_windows(device, root, WINDOW_BLOCKS);
        match (&compact, &windowed) {
            (Ok(Some(compact)), Ok(windowed)) => assert_eq!(compact, windowed),
            (Ok(None), _) | (Err(_), Err(_)) => {}
            _ => panic!("ownership paths disagree: {compact:?} vs {windowed:?}"),
        }
        windowed
    }
    #[cfg(not(test))]
    {
        if root.blocks > WINDOW_BLOCKS
            && let Some(summary) = ownership_compact(device, root)?
        {
            return Ok(summary);
        }
        ownership_in_windows(device, root, WINDOW_BLOCKS)
    }
}

/// `validate_ownership` with `window` blocks per forest pass. Tests pass
/// windows smaller than an allocation group to cross window boundaries.
pub(crate) fn ownership_in_windows(
    device: &mut impl BlockDevice,
    root: &Root,
    window: u64,
) -> Result<CheckSummary> {
    let workspace = crate::workspace::read(device, root)?;
    let mut reader = Reader::new(device, root);
    let mut summary = CheckSummary {
        metadata_pages: 0,
        data_blocks: 0,
        objects: 0,
        free_blocks: 0,
        inspected_files: 0,
        verified_units: 0,
        unreadable_ranges: 0,
    };
    let mut total_owned = 0u64;
    // Reuse one bitmap across ownership windows to keep its allocation bounded.
    let mut bits = Vec::new();
    for start in (0..root.blocks).step_by(window as usize) {
        let end = (start + window).min(root.blocks);
        bits.clear();
        bits.resize((end - start).div_ceil(8) as usize, 0);
        let mut ownership = Ownership {
            start,
            end,
            bits: std::mem::take(&mut bits),
            ranges: None,
            ranges_full: false,
            count: 0,
            pages: 0,
            data: 0,
        };
        walk_ownership(&mut reader, root, &workspace, &mut ownership)?;
        if start == 0 {
            summary.metadata_pages = ownership.pages;
            summary.data_blocks = ownership.data;
        }
        total_owned = total_owned
            .checked_add(ownership.count)
            .ok_or(Error::Corrupt("ownership total overflow"))?;
        reconcile_allocation_bitmaps(&mut reader, root, start, end, &mut ownership.bits)?;
        if !all_zero(&ownership.bits) {
            return Err(Error::Corrupt(
                "owned block is free in an implicit allocation group",
            ));
        }
        bits = ownership.bits;
    }
    summary.free_blocks = root
        .blocks
        .checked_sub(1024)
        .and_then(|count| count.checked_sub(total_owned))
        .and_then(|count| count.checked_add(workspace.len() as u64))
        .ok_or(Error::Corrupt("ownership exceeds volume"))?;
    if summary.free_blocks != root.free_blocks {
        return Err(Error::Corrupt("root free count disagrees with ownership"));
    }
    Ok(summary)
}

fn walk_ownership(
    reader: &mut Reader<'_, impl BlockDevice>,
    root: &Root,
    workspace: &[u64],
    ownership: &mut Ownership,
) -> Result<()> {
    for block in workspace {
        ownership.mark(*block, 1, root.blocks, root.workspace.block)?;
    }
    let mut visits = 0;
    reader.walk(
        reader.position(root.catalog, TreeKind::Catalog),
        &mut visits,
        &mut |_, block, level, records| {
            ownership.page(block, root.blocks)?;

            if level == 0 {
                for (key, value) in records {
                    if key[8] == 3 {
                        let physical = u64_le(&value[..8])?;
                        let count = u64::from(u32::from_le_bytes(
                            value[8..12]
                                .try_into()
                                .map_err(|_| Error::Corrupt("extent count"))?,
                        ));
                        ownership.data(physical, count, root.blocks, block)?;
                    }
                }
            }
            Ok(())
        },
    )?;
    walk_non_catalog_ownership(reader, root, &mut visits, ownership)
}

fn walk_non_catalog_ownership(
    reader: &mut Reader<'_, impl BlockDevice>,
    root: &Root,
    visits: &mut u64,
    ownership: &mut Ownership,
) -> Result<()> {
    reader.walk(
        reader.position(root.allocation, TreeKind::Allocation),
        visits,
        &mut |_, block, _, _| ownership.page(block, root.blocks),
    )?;
    reader.walk(
        reader.position(root.cleanup, TreeKind::Cleanup),
        visits,
        &mut |reader, block, level, records| {
            ownership.page(block, root.blocks)?;

            if level != 0 {
                return Ok(());
            }
            for (key, value) in records {
                match key[0] {
                    1 => {
                        let first = u64_be(&key[9..17])?;
                        let count = u64::from(u32::from_le_bytes(
                            value[..4]
                                .try_into()
                                .map_err(|_| Error::Corrupt("retirement count"))?,
                        ));
                        ownership.mark(first, count, root.blocks, block)?;
                    }
                    2 => {
                        if u64_be(&key[1..])? >= root.next_job {
                            return Err(Error::Corrupt("job exceeds allocated IDs").at_block(block));
                        }
                        let owner = u64_le(&value[..8])?;
                        if owner >= root.next_object {
                            return Err(
                                Error::Corrupt("job owner exceeds allocated IDs").at_block(block)
                            );
                        }
                        let mut last_end = 0;
                        let mut job_visits = 0;
                        reader.walk(
                            Position {
                                reference: tree_ref(&value[16..])?,
                                kind: TreeKind::Catalog,
                                parent_generation: root.generation,
                                level: None,
                            },
                            &mut job_visits,
                            &mut |_, page, level, records| {
                                ownership.page(page, root.blocks)?;

                                if level != 0 {
                                    return Ok(());
                                }
                                for (key, record) in records {
                                    if u64_be(&key[..8])? != owner
                                        || !(value[8]..=value[9]).contains(&key[8])
                                    {
                                        return Err(Error::Corrupt(
                                            "detached tree owner or kind mismatch",
                                        )
                                        .at_block(page));
                                    }
                                    if key[8] == 3 {
                                        let logical = u64_be(&key[9..])?;
                                        let count = u64::from(u32::from_le_bytes(
                                            record[8..12]
                                                .try_into()
                                                .map_err(|_| Error::Corrupt("extent count"))?,
                                        ));
                                        if logical < last_end {
                                            return Err(Error::Corrupt("detached extents overlap")
                                                .at_block(page));
                                        }
                                        last_end = logical + count;
                                        ownership.data(
                                            u64_le(&record[..8])?,
                                            count,
                                            root.blocks,
                                            page,
                                        )?;
                                    }
                                    if key[8] == 2 {
                                        crate::name::validate_disk_name(&record[12..], &key[9..])
                                            .map_err(|error| error.at_block(page))?;
                                    }
                                }
                                Ok(())
                            },
                        )?;
                    }
                    3 => {
                        let owner = u64_be(&key[1..])?;
                        if owner == 1
                            || owner >= root.next_object
                            || reader.inode_with(owner, |inode| Ok(inode[1] & 1 == 0))?
                        {
                            return Err(Error::Corrupt("invalid orphan marker").at_block(block));
                        }
                    }
                    _ => return Err(Error::Corrupt("unknown cleanup kind").at_block(block)),
                }
            }
            Ok(())
        },
    )?;
    Ok(())
}

pub(crate) fn ownership_compact(
    device: &mut impl BlockDevice,
    root: &Root,
) -> Result<Option<CheckSummary>> {
    let workspace = crate::workspace::read(device, root)?;
    let mut reader = Reader::new(device, root);
    let mut ownership = Ownership {
        start: 0,
        end: root.blocks,
        bits: Vec::new(),
        ranges: Some(Vec::new()),
        ranges_full: false,
        count: 0,
        pages: 0,
        data: 0,
    };
    if let Err(error) = walk_ownership(&mut reader, root, &workspace, &mut ownership) {
        if ownership.ranges_full {
            return Ok(None);
        }
        return Err(error);
    }
    let mut ranges = ownership
        .ranges
        .take()
        .expect("compact ownership records ranges");
    ranges.sort_unstable_by_key(|range| range.0);
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(Error::Corrupt("block has multiple owners").at_block(pair[1].2));
        }
    }
    let mut ranges = ranges.into_iter().peekable();
    let mut matched = 0u64;
    reader.walk(
        reader.position(root.allocation, TreeKind::Allocation),
        &mut 0,
        &mut |_, page, level, records| {
            if level != 0 {
                return Ok(());
            }
            for (key, bitmap) in records {
                let group_start = u64_be(key)?
                    .checked_mul(GROUP)
                    .ok_or(Error::Corrupt("allocation group overflow"))?;
                for block in
                    group_start.max(512)..group_start.saturating_add(GROUP).min(root.blocks - 512)
                {
                    while ranges.peek().is_some_and(|range| range.1 <= block) {
                        ranges.next();
                    }
                    let owned = ranges.peek().is_some_and(|range| range.0 <= block);
                    let set = bitmap[(block - group_start) as usize / 8] & (1 << (block % 8)) != 0;
                    if set != owned {
                        return Err(Error::Corrupt("allocation bitmap disagrees with ownership")
                            .at_block(page));
                    }
                    matched += u64::from(owned);
                }
            }
            Ok(())
        },
    )?;
    if matched != ownership.count {
        return Err(Error::Corrupt(
            "owned block is free in an implicit allocation group",
        ));
    }
    let free_blocks = root
        .blocks
        .checked_sub(1024)
        .and_then(|blocks| blocks.checked_sub(ownership.count))
        .and_then(|blocks| blocks.checked_add(workspace.len() as u64))
        .ok_or(Error::Corrupt("ownership exceeds volume"))?;
    if free_blocks != root.free_blocks {
        return Err(Error::Corrupt("root free count disagrees with ownership"));
    }
    Ok(Some(CheckSummary {
        metadata_pages: ownership.pages,
        data_blocks: ownership.data,
        objects: 0,
        free_blocks,
        inspected_files: 0,
        verified_units: 0,
        unreadable_ranges: 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{crc32c, decode_page, encode_leaf};
    use crate::volume::model::{FaultDevice, GEOMETRY, formatted_volume};
    use crate::{MountMode, Volume};
    use std::collections::{BTreeMap, BTreeSet};

    fn file_image(hole: bool, alias: bool, duplicate_link: bool) -> BTreeMap<u64, Page> {
        let mut image = formatted_volume().into_model_image();
        let mut root = Root::decode(&image[&256].0[..], 256, GEOMETRY).unwrap();
        let mut directory = decode_page(
            &image[&512].0[..],
            root.catalog,
            &root.uuid,
            TreeKind::Catalog,
            1,
            None,
            root.blocks,
        )
        .unwrap()
        .records[0]
            .1
            .to_vec();
        directory[32..40].copy_from_slice(&(if duplicate_link { 2u64 } else { 1 }).to_le_bytes());
        let mut file = directory.clone();
        file[0] = 1;
        file[32..40].fill(0);
        file[16..24].copy_from_slice(&65_536u64.to_le_bytes());
        file[24..32].copy_from_slice(&(if hole { 8u64 } else { 16 }).to_le_bytes());
        let mut entry = 2u64.to_le_bytes().to_vec();
        entry.extend_from_slice(&[1, 0, 1, 0, b'f']);
        let mut entry_key = catalog_key(1, 2, None);
        entry_key.push(b'f');
        let mut records = vec![
            (catalog_key(1, 1, None), directory),
            (entry_key.clone(), entry.clone()),
        ];
        if duplicate_link {
            entry_key[9] = b'g';
            entry[12] = b'g';
            records.push((entry_key, entry));
        }
        records.push((catalog_key(2, 1, None), file));
        let extent = |physical: u64| {
            let mut value = physical.to_le_bytes().to_vec();
            value.extend_from_slice(&8u32.to_le_bytes());
            value.extend_from_slice(&[0; 4]);
            value
        };
        records.push((catalog_key(2, 3, Some(0)), extent(4096)));
        if !hole {
            records.push((
                catalog_key(2, 3, Some(8)),
                extent(if alias { 4096 } else { 6144 }),
            ));
        }
        let mut checksums = vec![0; 1056];
        checksums[0] = 1;
        records.push((
            catalog_key(2, 4, Some(0)),
            crate::format::compact_group(&crate::format::expand_group(&checksums)).to_vec(),
        ));
        let borrowed: Vec<_> = records
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        image.insert(
            512,
            encode_leaf(
                root.catalog,
                &root.uuid,
                TreeKind::Catalog,
                &borrowed,
                root.blocks,
            )
            .unwrap(),
        );
        let mut bitmap = decode_page(
            &image[&513].0[..],
            root.allocation,
            &root.uuid,
            TreeKind::Allocation,
            1,
            None,
            root.blocks,
        )
        .unwrap()
        .records[0]
            .1
            .to_vec();
        for block in (4096..4104).chain(if !hole && !alias { 6144..6152 } else { 0..0 }) {
            bitmap[block / 8] |= 1 << (block % 8);
        }
        image.insert(
            513,
            encode_leaf(
                root.allocation,
                &root.uuid,
                TreeKind::Allocation,
                &[(&0u64.to_be_bytes(), &bitmap)],
                root.blocks,
            )
            .unwrap(),
        );
        root.next_object = 3;
        root.free_blocks -= if hole { 8 } else { 16 };
        image.insert(256, root.encode(256, GEOMETRY).unwrap());
        image.insert(
            root.blocks - 257,
            root.encode(root.blocks - 257, GEOMETRY).unwrap(),
        );
        image
    }

    /// Records page reads and metadata hints over a model image.
    struct Hinted {
        inner: FaultDevice,
        hinted: BTreeSet<u64>,
        unhinted_reads: Vec<u64>,
        reads: BTreeSet<u64>,
    }

    impl BlockDevice for Hinted {
        fn mode(&self) -> MountMode {
            self.inner.mode()
        }
        fn geometry(&mut self) -> Result<crate::Geometry> {
            self.inner.geometry()
        }
        fn read_exact_at(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
            let block = offset / BLOCK_BYTES as u64;
            if !self.hinted.contains(&block) {
                self.unhinted_reads.push(block);
            }
            self.reads.insert(block);
            self.inner.read_exact_at(offset, out)
        }
        fn prefetch_metadata(&mut self, offset: u64, len: usize) -> Result<()> {
            let first = offset / BLOCK_BYTES as u64;
            self.hinted
                .extend(first..first + (len / BLOCK_BYTES) as u64);
            Ok(())
        }
        fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
            self.inner.write_all_at(offset, data)
        }
        fn flush_durable(&mut self) -> Result<()> {
            self.inner.flush_durable()
        }
    }

    /// The check hints every child page before reading it, and hints
    /// nothing it does not read.
    #[test]
    fn check_hints_exactly_the_child_pages_it_reads() {
        let mut volume = formatted_volume();
        for index in 0..2000 {
            let name = crate::Name::parse(&format!("f{index:04}")).unwrap();
            drop(volume.create_file(crate::ROOT, name).unwrap());
        }
        volume.sync().unwrap();
        let image = volume.into_model_image();
        let root = Root::decode(&image[&256].0[..], 256, GEOMETRY).unwrap();
        let mut device = Hinted {
            inner: FaultDevice::new(image, MountMode::ReadOnly),
            hinted: BTreeSet::new(),
            unhinted_reads: Vec::new(),
            reads: BTreeSet::new(),
        };
        let summary = validate(&mut device, &root).unwrap();
        assert!(summary.metadata_pages > 50);
        let tree_roots = [
            root.catalog.block,
            root.allocation.block,
            root.cleanup.block,
        ];
        let workspace = crate::workspace::read(&mut device.inner, &root).unwrap();
        let unhinted: Vec<_> = device
            .unhinted_reads
            .iter()
            .filter(|block| !tree_roots.contains(block) && !workspace.contains(block))
            .filter(|block| **block != root.workspace.block)
            .collect();
        assert!(unhinted.is_empty(), "read before a hint: {unhinted:?}");
        assert!(device.hinted.is_subset(&device.reads));
    }

    #[test]
    fn check_accepts_fragmented_checksum_units_without_writing_source() {
        let image = file_image(false, false, false);
        let device = FaultDevice::new(image.clone(), MountMode::ReadOnly);
        let media = device.media.clone();
        let mut volume = Volume::open(device).unwrap();
        let summary = volume.check().unwrap();
        assert_eq!(
            (summary.metadata_pages, summary.data_blocks, summary.objects),
            (3, 16, 2)
        );
        assert_eq!(media.borrow().durable, image);
        assert!(media.borrow().events.is_empty());
    }

    #[test]
    fn check_skips_empty_object_id_windows() {
        let mut image = file_image(false, false, false);
        let mut root = Root::decode(&image[&256].0[..], 256, GEOMETRY).unwrap();
        let high_id = i64::MAX as u64 - 1;
        let decoded = decode_page(
            &image[&512].0[..],
            root.catalog,
            &root.uuid,
            TreeKind::Catalog,
            root.generation,
            None,
            root.blocks,
        )
        .unwrap();
        let mut records: Vec<_> = decoded
            .records
            .iter()
            .map(|(key, value)| (key.to_vec(), value.to_vec()))
            .collect();
        for (key, value) in &mut records {
            if key[8] == 2 {
                value[..8].copy_from_slice(&high_id.to_le_bytes());
            } else if key[..8] == 2u64.to_be_bytes() {
                key[..8].copy_from_slice(&high_id.to_be_bytes());
            }
        }
        let borrowed: Vec<_> = records
            .iter()
            .map(|(key, value)| (key.as_slice(), value.as_slice()))
            .collect();
        image.insert(
            512,
            encode_leaf(
                root.catalog,
                &root.uuid,
                TreeKind::Catalog,
                &borrowed,
                root.blocks,
            )
            .unwrap(),
        );
        root.next_object = i64::MAX as u64;
        image.insert(256, root.encode(256, GEOMETRY).unwrap());
        image.insert(
            root.blocks - 257,
            root.encode(root.blocks - 257, GEOMETRY).unwrap(),
        );
        let device = FaultDevice::new(image.clone(), MountMode::ReadOnly);
        let mut volume = Volume::open(device).unwrap();
        assert_eq!(volume.check().unwrap().objects, 2);
        assert!(Volume::open(FaultDevice::new(image, MountMode::ReadWrite)).is_ok());
    }

    #[test]
    fn check_rejects_partial_units_double_ownership_and_multiple_links() {
        for (hole, alias, duplicate_link) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let image = file_image(hole, alias, duplicate_link);
            let device = FaultDevice::new(image, MountMode::ReadOnly);
            let mut volume = Volume::open(device).unwrap();
            assert!(matches!(
                volume.check(),
                Err(Error::Corrupt(_) | Error::Corruption { .. })
            ));
        }
    }

    #[test]
    fn writable_open_checks_allocation_before_any_mirror_or_reclamation() {
        let mut image = file_image(false, false, false);
        let allocation = image.get_mut(&513).unwrap();
        // Leaf record: 80-byte header, 4-byte lengths, 8-byte group key.
        allocation.0[92 + 512 / 8] &= !(1 << (512 % 8));
        allocation.0[64..68].fill(0);
        let crc = crc32c(&allocation.0[..]);
        allocation.0[64..68].copy_from_slice(&crc.to_le_bytes());
        image.get_mut(&(GEOMETRY.blocks() - 257)).unwrap().0[1] ^= 1;
        let device = FaultDevice::new(image.clone(), MountMode::ReadWrite);
        let media = device.media.clone();
        assert!(matches!(
            Volume::open(device),
            Err(Error::Corruption { block: 513, .. })
        ));
        assert_eq!(media.borrow().durable, image);
        assert!(media.borrow().events.is_empty());
    }
}
