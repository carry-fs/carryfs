//! Read-only inspection and recovery. Disk traversal never creates transactions.

use std::fs::{File, FileTimes};
use std::io::{Seek, SeekFrom, Write};

use crate::format::TreeKind;
use crate::tree::u64_be;
use crate::{BlockDevice, CheckSummary, Error, MountMode, Name, Result};

use super::file::{Extent, UnitError, extent_key, group_key, inspect_unit_into};
use super::namespace::{Inode, inode_key};
use super::{Attributes, DirectoryCursor, DirectoryEntry, Handle, ObjectId, ObjectKind, Volume};

const UNIT_BYTES: u64 = 65_536;

/// One streamed inspection failure. References are valid during the callback.
#[derive(Debug)]
pub struct Finding<'a> {
    /// Object being inspected, when known.
    pub object: Option<ObjectId>,
    /// Relative extraction path; empty for the selected object or non-extraction checks.
    pub path: &'a [Name],
    /// First unreadable byte in a file, or None for a structural failure.
    pub offset: Option<u64>,
    /// Unreadable byte count; zero when no data range can be identified.
    pub length: u64,
    /// Original failure, including its block or operating-system cause when available.
    pub error: &'a Error,
}

/// Recovery totals. Missing ranges are reported separately from genuine sparse holes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractionSummary {
    /// Objects created at the destination, including partial files.
    pub objects: u64,
    /// Files whose backed-unit enumeration finished, including files with damaged units.
    pub files: u64,
    /// Bytes copied after checksum verification; excludes holes and unreadable ranges.
    pub verified_bytes: u64,
    /// Data units that could not be read or verified.
    pub unreadable_ranges: u64,
    /// Whether enumeration finished. True does not imply every data unit was readable.
    pub complete: bool,
}

/// Destination owner for recovery. The empty path names the selected output object.
///
/// Implementations must reject existing entries and source aliases, follow no
/// destination symlinks, and hold directory handles to prevent path replacement
/// from redirecting writes. Returned files must be new, writable, and seekable.
/// The caller, which knows the source identity, is responsible for these checks.
/// Extraction sets a file's modification time once its data is written; the
/// sink restores those of directories and symlinks. No destination durability
/// is implied.
pub trait ExtractionSink {
    /// Create a new directory at validated relative name components.
    fn create_directory(&mut self, path: &[Name], attributes: &Attributes) -> Result<()>;
    /// Create a new regular file at validated relative name components.
    fn create_file(&mut self, path: &[Name], attributes: &Attributes) -> Result<File>;
    /// Create a new symlink to the stored `target` bytes, without resolving it.
    fn create_symlink(
        &mut self,
        path: &[Name],
        target: &[u8],
        attributes: &Attributes,
    ) -> Result<()>;
    /// Give the file or symlink already created at `existing` another name at
    /// `path`. On failure extraction writes `path` as a separate copy.
    fn create_link(&mut self, path: &[Name], existing: &[Name]) -> Result<()>;
}

#[derive(Default)]
struct UnitCounts {
    verified: u64,
    bytes: u64,
    unreadable: u64,
}

struct FileScan<'a> {
    path: &'a [Name],
    output: Option<&'a mut UnitWriter<'a>>,
    report: &'a mut dyn FnMut(Finding<'_>),
    counts: &'a mut UnitCounts,
    reuse_cache: bool,
    /// Told the file's verified bytes so far, after each checksum group.
    progress: Option<&'a mut dyn FnMut(u64)>,
}

type UnitWriter<'a> = dyn FnMut(u64, &[u8]) -> Result<()> + 'a;

// Only source failures become incomplete recovery. Destination failures abort.
enum ExtractionError {
    Source(Error),
    Destination(Error),
}
impl From<Error> for ExtractionError {
    fn from(error: Error) -> Self {
        Self::Source(error)
    }
}
impl ExtractionError {
    fn into_error(self) -> Error {
        match self {
            Self::Source(error) | Self::Destination(error) => error,
        }
    }
}

fn metadata_finding(
    report: &mut dyn FnMut(Finding<'_>),
    object: Option<ObjectId>,
    path: &[Name],
    error: &Error,
) {
    report(Finding {
        object,
        path,
        offset: None,
        length: 0,
        error,
    });
}

struct Directory {
    object: ObjectId,
    handle: Handle,
    cursor: Option<DirectoryCursor>,
    entries: std::vec::IntoIter<DirectoryEntry>,
}

impl<D: BlockDevice> Volume<D> {
    fn inspection_mode(&self) -> Result<()> {
        self.readable()?;
        if self.device.as_ref().ok_or(Error::Ejected)?.mode() != MountMode::ReadOnly {
            return Err(Error::InvalidInput(
                "inspection requires a read-only device",
            ));
        }
        Ok(())
    }

    /// Run the structural check, reporting the first error before returning it.
    /// Requires read-only access. No file data is read and no writes are issued.
    pub fn check_with_report(
        &mut self,
        report: &mut dyn FnMut(Finding<'_>),
    ) -> Result<CheckSummary> {
        self.inspection_mode()?;
        self.check().inspect_err(|error| {
            report(Finding {
                object: None,
                path: &[],
                offset: None,
                length: 0,
                error,
            });
        })
    }

    /// Check structure, then verify all catalog file data, including orphan files.
    ///
    /// Structural errors stop the scan and return Err. Data errors are reported
    /// and counted while scanning continues; inspect `unreadable_ranges` even
    /// when this returns Ok. Detached retired data and sparse holes are skipped.
    ///
    /// The structural check reads every metadata page. The data pass then walks
    /// the catalog in key order and keeps pages it has verified in the bounded
    /// tree cache for the length of the run, since a fresh descent per file
    /// re-read every sibling of every branch on the path. The device
    /// is read-only and held exclusively, so a cached page cannot change under
    /// the scan.
    pub fn scrub(&mut self, report: &mut dyn FnMut(Finding<'_>)) -> Result<CheckSummary> {
        self.scrub_with_progress(report, &mut |_| {})
    }

    /// [`Volume::scrub`], telling `progress` the file data bytes verified so
    /// far, at most 16 MiB apart. Unreadable ranges and holes don't count.
    pub fn scrub_with_progress(
        &mut self,
        report: &mut dyn FnMut(Finding<'_>),
        progress: &mut dyn FnMut(u64),
    ) -> Result<CheckSummary> {
        self.inspection_mode()?;
        self.cache = crate::tree::Cache::default();
        // Retain verified catalog leaves from the structural preflight so
        // `scrub_data` does not re-read and re-decode them immediately after.
        let summary = {
            let device = self.device.as_mut().ok_or(Error::Ejected)?;
            let root = self
                .root
                .as_ref()
                .ok_or(Error::InvalidInput("volume is not published"))?;
            let result = crate::check::validate_keeping(device, root, &mut self.cache);
            self.record_corruption(result)
        }
        .inspect_err(|error| {
            report(Finding {
                object: None,
                path: &[],
                offset: None,
                length: 0,
                error,
            });
        })?;
        self.inspection_metadata_cache = true;
        let result = self.scrub_data(summary, report, progress);
        self.inspection_metadata_cache = false;
        self.cache = crate::tree::Cache::default();
        result
    }

    fn scrub_data(
        &mut self,
        mut summary: CheckSummary,
        report: &mut dyn FnMut(Finding<'_>),
        progress: &mut dyn FnMut(u64),
    ) -> Result<CheckSummary> {
        let mut verified = 0_u64;
        let mut start = inode_key(1);
        loop {
            let record = self
                .read_catalog(|forest, catalog| {
                    let Some((key, value)) =
                        forest.scan(&catalog, TreeKind::Catalog, &start, 1)?.pop()
                    else {
                        return Ok(None);
                    };
                    if key.len() != 9 || key[8] != 1 {
                        return Err(Error::Corrupt("catalog object has no inode"));
                    }
                    Ok(Some((ObjectId(u64_be(&key[..8])?), Inode::decode(&value)?)))
                })
                .inspect_err(|error| metadata_finding(report, None, &[], error))?;
            let Some((object, inode)) = record else { break };
            if inode.kind == ObjectKind::File {
                let mut counts = UnitCounts::default();
                let mut file_progress = |bytes| progress(verified + bytes);
                self.inspect_file(
                    object,
                    inode.size,
                    FileScan {
                        path: &[],
                        output: None,
                        report,
                        counts: &mut counts,
                        reuse_cache: true,
                        progress: Some(&mut file_progress),
                    },
                )
                .map_err(ExtractionError::into_error)
                .inspect_err(|error| metadata_finding(report, Some(object), &[], error))?;
                verified += counts.bytes;
                summary.inspected_files += 1;
                summary.verified_units += counts.verified;
                summary.unreadable_ranges += counts.unreadable;
            }
            let Some(next) = object.0.checked_add(1) else {
                break;
            };
            start = inode_key(next);
        }
        Ok(summary)
    }

    // Enumerate checksum records, not logical file offsets, so a multi-terabyte
    // hole takes no reads. On the first pass we scan from `extent_key(0)` so
    // small/medium files fetch their extents, first checksum group, and
    // whether any further group exists in a single catalog descent.
    fn inspect_file(
        &mut self,
        object: ObjectId,
        size: u64,
        mut scan: FileScan<'_>,
    ) -> std::result::Result<(), ExtractionError> {
        let mut group_prefix = [0u8; 9];
        group_prefix[..8].copy_from_slice(&object.0.to_be_bytes());
        group_prefix[8] = 4;
        let mut object_end = group_prefix;
        object_end[8] = 5;
        let file_end_blocks = size.div_ceil(4096);
        let mut start = extent_key(object.0, 0).to_vec();
        let mut first_pass = true;
        let mut unit_buf = Vec::new();
        loop {
            let mut has_more = false;
            let mut seen = 0usize;
            let limit = if first_pass { 64 } else { 2 };
            let outcome = self.with_catalog_forest(scan.reuse_cache, |forest, root| {
                let mut held = Vec::new();
                let mut found_group: Option<(Vec<u8>, Vec<u8>)> = None;
                let visit = |key: &[u8], value: &[u8]| {
                    seen += 1;
                    if first_pass && key.len() == 17 && key[8] == 3 {
                        if let Some(extent) = Extent::of_slices(object.0, key, value)? {
                            held.push(extent);
                        }
                        return Ok(true);
                    }
                    if key.len() == 17 && key[..9] == group_prefix {
                        if found_group.is_none() {
                            found_group = Some((key.to_vec(), value.to_vec()));
                            return Ok(true);
                        }
                        has_more = true;
                    }
                    Ok(false)
                };
                let catalog = match root {
                    Ok(catalog) => {
                        forest.scan_before_with(
                            &catalog,
                            TreeKind::Catalog,
                            &start,
                            Some(&object_end),
                            limit,
                            visit,
                        )?;
                        catalog
                    }
                    Err(root_ref) => forest.scan_root_before_with(
                        root_ref,
                        TreeKind::Catalog,
                        &start,
                        Some(&object_end),
                        limit,
                        visit,
                    )?,
                };
                let Some((key, value)) = found_group.take() else {
                    return Ok(None);
                };
                let group = u64_be(&key[9..])?;
                let present = value
                    .get(..32)
                    .ok_or(Error::Corrupt("checksum group slot"))?;
                let mut destination = Ok(());
                'slots: for (byte_idx, &byte) in present.iter().enumerate() {
                    let mut mask = byte;
                    while mask != 0 {
                        let bit = mask.trailing_zeros() as usize;
                        mask &= mask - 1;
                        let slot = byte_idx * 8 + bit;
                        let unit = group
                            .checked_mul(256)
                            .and_then(|n| n.checked_add(slot as u64))
                            .ok_or(Error::Corrupt("checksum unit overflow"))?;
                        let offset = unit
                            .checked_mul(UNIT_BYTES)
                            .filter(|offset| *offset < size)
                            .ok_or(Error::Corrupt("checksum past EOF"))?;
                        match inspect_unit_into(
                            forest,
                            &catalog,
                            object.0,
                            size,
                            unit,
                            Some(&value),
                            Some((&mut held, file_end_blocks)),
                            &mut unit_buf,
                        ) {
                            Ok(true) => {
                                if let Some(write) = scan.output.as_mut() {
                                    destination = write(offset, &unit_buf)
                                        .map_err(ExtractionError::Destination);
                                    if destination.is_err() {
                                        break 'slots;
                                    }
                                }
                                scan.counts.verified += 1;
                                scan.counts.bytes += unit_buf.len() as u64;
                            }
                            Ok(false) => {
                                return Err(Error::Corrupt("enumerated checksum disappeared"));
                            }
                            Err(UnitError::Metadata(error)) => return Err(error),
                            Err(UnitError::Data(error)) => {
                                (scan.report)(Finding {
                                    object: Some(object),
                                    path: scan.path,
                                    offset: Some(offset),
                                    length: (size - offset).min(UNIT_BYTES),
                                    error: &error,
                                });
                                scan.counts.unreadable += 1;
                            }
                        }
                    }
                }
                Ok(Some((key, destination)))
            })?;
            match outcome {
                Some((key, destination)) => {
                    destination?;
                    if let Some(progress) = scan.progress.as_mut() {
                        progress(scan.counts.bytes);
                    }
                    // A scan cut off at `limit` may have stopped on this group.
                    if !has_more && seen < limit {
                        break;
                    }
                    first_pass = false;
                    start = key;
                    start.push(0);
                }
                None => {
                    if first_pass && seen == 64 {
                        // More than 64 extents preceded group 0; jump straight to group 0.
                        first_pass = false;
                        start = group_key(object.0, 0).to_vec();
                        continue;
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// Copy verified backed units, skipping and reporting unreadable data.
    pub(super) fn copy_verified_file(
        &mut self,
        object: ObjectId,
        size: u64,
        path: &[Name],
        write: &mut UnitWriter<'_>,
        report: &mut dyn FnMut(Finding<'_>),
    ) -> Result<(u64, u64)> {
        let mut counts = UnitCounts::default();
        self.inspect_file(
            object,
            size,
            FileScan {
                path,
                output: Some(write),
                report,
                counts: &mut counts,
                reuse_cache: false,
                progress: None,
            },
        )
        .map_err(ExtractionError::into_error)?;
        Ok((counts.bytes, counts.unreadable))
    }

    /// Extract a file, symlink, or directory subtree to a source-preserving
    /// destination.
    ///
    /// Requires read-only access. A full structural preflight runs before any
    /// destination creation; structural damage returns an incomplete summary
    /// and a finding. This version does not salvage structurally damaged trees.
    /// Data failures leave explicitly reported unwritten ranges and recovery
    /// continues. Check both `complete` and `unreadable_ranges` on success.
    /// Destination failures return Err and may leave partial output.
    pub fn extract_to(
        &mut self,
        object: ObjectId,
        destination: &mut dyn ExtractionSink,
        report: &mut dyn FnMut(Finding<'_>),
    ) -> Result<ExtractionSummary> {
        self.inspection_mode()?;
        let mut summary = ExtractionSummary::default();
        if self.check_with_report(report).is_err() {
            return Ok(summary);
        }
        self.attributes_fresh(object)?;
        let mut directories: Vec<Directory> = Vec::new();
        let mut path = Vec::new();
        let mut pending = Some(object);
        let mut active = object;
        // The first path of each object with other names, which later names
        // link to. ponytail: one path per such object in the subtree.
        let mut first_names = std::collections::BTreeMap::<ObjectId, Vec<Name>>::new();
        let result = (|| -> std::result::Result<(), ExtractionError> {
            loop {
                if let Some(object) = pending.take() {
                    active = object;
                    let attributes = self.attributes_fresh(object)?;
                    let linked = attributes.kind != ObjectKind::Directory
                        && attributes.links > 1
                        && match first_names.get(&object) {
                            Some(existing) => destination.create_link(&path, existing).is_ok(),
                            None => {
                                first_names.insert(object, path.clone());
                                false
                            }
                        };
                    if linked {
                        summary.objects += 1;
                        path.pop();
                    } else {
                        match attributes.kind {
                            ObjectKind::File => {
                                let mut file = destination
                                    .create_file(&path, &attributes)
                                    .map_err(ExtractionError::Destination)?;
                                summary.objects += 1;
                                file.set_len(attributes.size).map_err(|e| {
                                    ExtractionError::Destination(Error::io(
                                        "size extraction output",
                                        e,
                                    ))
                                })?;
                                let mut counts = UnitCounts::default();
                                let mut write = |offset, bytes: &[u8]| {
                                    file.seek(SeekFrom::Start(offset))
                                        .and_then(|_| file.write_all(bytes))
                                        .map_err(|error| {
                                            Error::io("write extraction output", error)
                                        })
                                };
                                let result = self.inspect_file(
                                    object,
                                    attributes.size,
                                    FileScan {
                                        path: &path,
                                        output: Some(&mut write),
                                        report,
                                        counts: &mut counts,
                                        reuse_cache: false,
                                        progress: None,
                                    },
                                );
                                summary.verified_bytes += counts.bytes;
                                summary.unreadable_ranges += counts.unreadable;
                                result?;
                                let modified = attributes.modification.into();
                                file.set_times(FileTimes::new().set_modified(modified))
                                    .map_err(|e| {
                                        ExtractionError::Destination(Error::io(
                                            "restore extracted times",
                                            e,
                                        ))
                                    })?;
                                summary.files += 1;
                                path.pop();
                            }
                            ObjectKind::Symlink => {
                                let target = self.read_symlink_fresh(object)?;
                                destination
                                    .create_symlink(&path, &target, &attributes)
                                    .map_err(ExtractionError::Destination)?;
                                summary.objects += 1;
                                path.pop();
                            }
                            ObjectKind::Directory => {
                                let handle = self.retain_object_fresh(object)?;
                                // Register the handle before fallible work so every exit closes it.
                                directories.push(Directory {
                                    object,
                                    handle,
                                    cursor: None,
                                    entries: Vec::new().into_iter(),
                                });
                                destination
                                    .create_directory(&path, &attributes)
                                    .map_err(ExtractionError::Destination)?;
                                summary.objects += 1;
                                let dir = directories.last_mut().ok_or(Error::LimitExceeded)?;
                                let page = self.read_directory_fresh(&dir.handle, None)?;
                                dir.entries = page.entries.into_iter();
                                dir.cursor = page.cursor;
                            }
                        }
                    }
                }
                let Some(dir) = directories.last_mut() else {
                    break;
                };
                if let Some(entry) = dir.entries.next() {
                    path.push(entry.name);
                    pending = Some(entry.object);
                } else if let Some(cursor) = dir.cursor.take() {
                    active = dir.object;
                    let page = self.read_directory_fresh(&dir.handle, Some(&cursor))?;
                    dir.entries = page.entries.into_iter();
                    dir.cursor = page.cursor;
                } else {
                    let dir = directories.pop().ok_or(Error::LimitExceeded)?;
                    self.close_handle(dir.handle)?;
                    path.pop();
                }
            }
            Ok(())
        })();
        let mut close_result = Ok(());
        for dir in directories {
            if let Err(error) = self.close_handle(dir.handle) {
                close_result = Err(error);
            }
        }
        close_result?;
        match result {
            Ok(()) => summary.complete = true,
            Err(ExtractionError::Source(error)) => {
                metadata_finding(report, Some(active), &path, &error)
            }
            Err(ExtractionError::Destination(error)) => return Err(error),
        }
        Ok(summary)
    }
}
