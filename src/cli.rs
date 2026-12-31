//! Offline CLI transfer. Keep host paths out of the filesystem core.

use std::ffi::{OsStr, OsString};
use std::path::Path;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
use std::{fs, os::unix::ffi::OsStrExt};

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
use carryfs_core::{AttributeChange, Mode, NewAttributes, ObjectKind};
use carryfs_core::{Finding, ImageDevice, MountMode, Volume};
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    windows
))]
use carryfs_core::{Name, ObjectId, ROOT};

#[cfg(target_os = "macos")]
mod authopen;
pub(super) mod fsck;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
mod host;
#[cfg(windows)]
mod host_windows;
#[cfg(windows)]
use host_windows as host;
#[cfg(target_os = "linux")]
mod image_linux;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn report(finding: Finding<'_>) {
    let path = finding
        .path
        .iter()
        .map(|n| String::from_utf8_lossy(n.stored()))
        .collect::<Vec<_>>()
        .join("/");
    match finding.offset {
        Some(offset) => eprintln!(
            "carryfs: {path:?} {:?} bytes {offset}..{}: {}",
            finding.object,
            offset + finding.length,
            finding.error
        ),
        None => eprintln!("carryfs: {path:?} {:?}: {}", finding.object, finding.error),
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    windows
))]
fn names(path: &OsStr) -> Result<Vec<Name>> {
    let path = path.to_str().ok_or("CarryFS path must be UTF-8")?;
    if !path.starts_with('/') {
        return Err("CarryFS paths must be absolute".into());
    }
    if path == "/" {
        return Ok(Vec::new());
    }
    path[1..]
        .split('/')
        .map(|part| Name::parse(part).map_err(Into::into))
        .collect()
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    windows
))]
fn resolve(volume: &mut Volume<ImageDevice>, path: &[Name]) -> Result<ObjectId> {
    let mut object = ROOT;
    for name in path {
        object = volume.lookup(object, name)?;
    }
    Ok(object)
}

/// Whether `path` is a device whose size this platform reports.
pub(super) fn is_sized_device(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_block_device())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// The length to open `path` with as a raw device, or `None` for an image:
/// the one from `--bytes`, or else the size a block device reports.
pub(super) fn device_bytes(path: &Path, given: Option<u64>) -> Result<Option<u64>> {
    use std::io::Seek;
    if given.is_some() || !is_sized_device(path) {
        return Ok(given);
    }
    Ok(Some(
        std::fs::File::open(path)?.seek(std::io::SeekFrom::End(0))?,
    ))
}

/// Open an image read-only, or a raw device, of `bytes` bytes if given.
///
/// A device is held exclusively for as long as it is open, so a mount can
/// neither be in place nor start while it is read. That also keeps `get` from
/// writing into the volume it reads.
pub(super) fn open_read_only(path: &Path, bytes: Option<u64>) -> Result<ImageDevice> {
    let Some(bytes) = device_bytes(path, bytes)? else {
        #[cfg(target_os = "linux")]
        return image_linux::open(path, MountMode::ReadOnly);
        #[cfg(not(target_os = "linux"))]
        return Ok(ImageDevice::open(path, MountMode::ReadOnly)?);
    };
    Ok(ImageDevice::from_device_file(
        open_exclusive(path, MountMode::ReadOnly)?,
        bytes,
    )?)
}

/// The message when a mount or another program already holds the device.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const IN_USE: &str = "the device is in use: unmount or eject it first";

/// Open the raw node a mounted daemon locks, and take the same lock: resolve
/// symlinks, and read `/dev/diskN` through `/dev/rdiskN`, since each node has
/// a lock of its own. `/dev/fd/0` is a device a privileged parent opened and
/// passed as standard input: use that descriptor, since macOS rechecks the
/// node's permissions when `/dev/fd/0` is opened again.
#[cfg(target_os = "macos")]
fn open_exclusive(path: &Path, mode: MountMode) -> Result<fs::File> {
    let file = if path == Path::new("/dev/fd/0") {
        use std::os::fd::AsFd;
        fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?)
    } else {
        open_node(path, mode)?
    };
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(IN_USE.into()),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
fn open_node(path: &Path, mode: MountMode) -> Result<fs::File> {
    let path = fs::canonicalize(path)?;
    let path = match (path.parent(), path.file_name().and_then(OsStr::to_str)) {
        (Some(dev), Some(name)) if dev == Path::new("/dev") && name.starts_with("disk") => {
            dev.join(format!("r{name}"))
        }
        _ => path,
    };
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(mode == MountMode::ReadWrite)
        .open(&path)
    {
        Err(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied
                && mode == MountMode::ReadOnly =>
        {
            authopen::open_read_only(&path)?
        }
        result => result?,
    };
    Ok(file)
}

/// Open the device with the kernel's exclusive claim, which a mounted
/// filesystem holds and a mount takes: it fails while either is in place.
#[cfg(target_os = "linux")]
fn open_exclusive(path: &Path, mode: MountMode) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_EXCL in asm-generic, which x86, Arm, and RISC-V use.
    const O_EXCL: i32 = 0o200;
    match fs::OpenOptions::new()
        .read(true)
        .write(mode == MountMode::ReadWrite)
        .custom_flags(O_EXCL)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::ResourceBusy => Err(IN_USE.into()),
        result => Ok(result?),
    }
}

/// Open the partition with no sharing, which is how the CarryFS service owns
/// a mounted one: the open fails while any other handle has the volume, and
/// every later open, the service's included, fails until this one closes.
/// `/dev/fd/0`, as on macOS, is a partition an elevated CarryFS Manager opened
/// that way and passed as standard input.
#[cfg(windows)]
fn open_exclusive(path: &Path, mode: MountMode) -> Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsHandle;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    if path == Path::new("/dev/fd/0") {
        return Ok(std::io::stdin().as_handle().try_clone_to_owned()?.into());
    }
    match std::fs::OpenOptions::new()
        .read(true)
        .write(mode == MountMode::ReadWrite)
        .share_mode(0)
        .open(path)
    {
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Err(IN_USE.into()),
        result => Ok(result?),
    }
}

#[cfg(target_os = "freebsd")]
fn open_exclusive(path: &Path, mode: MountMode) -> Result<std::fs::File> {
    Ok(carryfs_core::freebsd::open_device(path, mode)?)
}

#[cfg(target_os = "netbsd")]
fn open_exclusive(path: &Path, mode: MountMode) -> Result<std::fs::File> {
    Ok(carryfs_core::netbsd::open_device(path, mode)?)
}

/// Other platforms open the device without excluding a mount.
#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    windows
)))]
fn open_exclusive(path: &Path, mode: MountMode) -> Result<std::fs::File> {
    if mode == MountMode::ReadWrite {
        return Err("offline repair is unsupported on this platform".into());
    }
    Ok(std::fs::File::open(path)?)
}

pub(super) fn scrub(image: &Path, device_bytes: Option<u64>, progress: bool) -> Result<()> {
    let mut volume = Volume::open(open_read_only(image, device_bytes)?)?;
    // Findings carry the original cause; avoid logging the terminal error twice.
    let mut reported = false;
    let summary = volume.scrub_with_progress(
        &mut |finding| {
            reported = true;
            report(finding)
        },
        &mut |bytes| {
            if progress {
                eprintln!("progress {bytes}");
            }
        },
    );
    let summary = summary.map_err(|error| -> Box<dyn std::error::Error> {
        if reported {
            "scrub stopped; see reported failures".into()
        } else {
            error.into()
        }
    })?;
    volume.eject()?;
    println!(
        "Scrub: {} files, {} verified units, {} unreadable ranges",
        summary.inspected_files, summary.verified_units, summary.unreadable_ranges
    );
    if summary.unreadable_ranges != 0 {
        return Err("scrub found unreadable data".into());
    }
    Ok(())
}

/// Open an image for writing.
fn open_writable(image: &Path) -> Result<ImageDevice> {
    #[cfg(target_os = "linux")]
    return image_linux::open(image, MountMode::ReadWrite);
    #[cfg(not(target_os = "linux"))]
    return Ok(ImageDevice::open(image, MountMode::ReadWrite)?);
}

/// End a command that fails with `error`. If it left nothing unpublished, the
/// volume is closed as cleanly as it was opened, so the next mount need not
/// check it.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn refuse(
    volume: &mut Volume<ImageDevice>,
    error: Box<dyn std::error::Error>,
) -> Box<dyn std::error::Error> {
    if !volume.is_faulted()
        && !volume.has_unsynced_changes()
        && let Err(error) = volume.mark_clean()
    {
        eprintln!("carryfs: {error}");
    }
    error
}

/// Let an image CarryFS 0.1.0 formatted take writes.
pub(super) fn upgrade(image: &Path) -> Result<()> {
    let changed = Volume::upgrade(open_writable(image)?)?;
    println!(
        "{}",
        if changed {
            "Image upgraded; CarryFS 0.1.0 can no longer open it"
        } else {
            "Image is already up to date"
        }
    );
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    windows
))]
pub(super) fn get(
    image: &Path,
    device_bytes: Option<u64>,
    source: &OsStr,
    output: &Path,
) -> Result<()> {
    let mut volume = Volume::open(open_read_only(image, device_bytes)?)?;
    let object = resolve(&mut volume, &names(source)?)?;
    let mut sink = host::Sink::new(output)?;
    let summary = volume.extract_to(object, &mut sink, &mut report)?;
    sink.finish()?;
    volume.eject()?;
    println!(
        "Extraction: {} objects, {} verified bytes, {} unreadable ranges, traversal complete: {}",
        summary.objects, summary.verified_bytes, summary.unreadable_ranges, summary.complete
    );
    if !summary.complete || summary.unreadable_ranges != 0 {
        return Err("incomplete extraction; partial output retained".into());
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    windows
)))]
pub(super) fn get(_: &Path, _: Option<u64>, _: &OsStr, _: &Path) -> Result<()> {
    Err(
        "secure extraction is implemented only on Linux, macOS, FreeBSD, NetBSD, and Windows"
            .into(),
    )
}

/// The mode and, on macOS, the Finder hidden flag of a host object.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn host_attributes(metadata: &fs::Metadata) -> NewAttributes {
    use std::os::unix::fs::PermissionsExt;
    #[cfg(target_os = "macos")]
    let hidden = {
        use std::os::macos::fs::MetadataExt;
        metadata.st_flags() & host::UF_HIDDEN != 0
    };
    #[cfg(not(target_os = "macos"))]
    let hidden = false;
    NewAttributes {
        mode: Some(Mode::from_host(metadata.permissions().mode())),
        hidden,
    }
}

/// Print the mode and hidden state of `path` in `image`, after applying
/// `changes`: `mode=OCTAL` and `hidden=yes` or `hidden=no`.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
pub(super) fn attr(image: &Path, path: &OsStr, changes: &[OsString]) -> Result<()> {
    const USAGE: &str = "expected mode=OCTAL (0 through 777) or hidden=yes|no";
    let mut change = AttributeChange::default();
    for text in changes {
        match text.to_str().ok_or(USAGE)?.split_once('=') {
            Some(("mode", octal)) => {
                let bits = u32::from_str_radix(octal, 8).map_err(|_| USAGE)?;
                if bits > 0o777 {
                    return Err(USAGE.into());
                }
                change.mode = Some(Mode::from_host(bits));
            }
            Some(("hidden", "yes")) => change.hidden = Some(true),
            Some(("hidden", "no")) => change.hidden = Some(false),
            _ => return Err(USAGE.into()),
        }
    }
    let path = names(path)?;
    let device = if change == AttributeChange::default() {
        open_read_only(image, None)?
    } else {
        open_writable(image)?
    };
    let mut volume = Volume::open(device)?;
    let object = resolve(&mut volume, &path).map_err(|error| refuse(&mut volume, error))?;
    if change != AttributeChange::default() {
        let handle = volume.retain_object(object)?;
        let result = volume.set_attributes(&handle, change);
        volume.close_handle(handle)?;
        result?;
    }
    let attributes = volume.attributes(object)?;
    volume.eject()?;
    let kind = match attributes.kind {
        ObjectKind::File => "file",
        ObjectKind::Directory => "directory",
        ObjectKind::Symlink => "symlink",
    };
    println!(
        "{kind} {:04o}{}",
        attributes.mode.bits(),
        if attributes.hidden { " hidden" } else { "" }
    );
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
)))]
pub(super) fn attr(_: &Path, _: &OsStr, _: &[OsString]) -> Result<()> {
    Err("attr is implemented only on Linux, macOS, FreeBSD, and NetBSD".into())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn import_file(
    volume: &mut Volume<ImageDevice>,
    source: &Path,
    parent: ObjectId,
    name: Name,
    image: &fs::Metadata,
) -> Result<()> {
    use std::os::unix::fs::{FileExt, MetadataExt};
    // A Linux write lease stops even this process from reopening its image.
    #[cfg(target_os = "linux")]
    {
        let metadata = fs::metadata(source)?;
        if metadata.dev() == image.dev() && metadata.ino() == image.ino() {
            return Err("cannot import the open image into itself".into());
        }
    }
    let input = host::open_source(source)?;
    let metadata = input.metadata()?;
    if metadata.dev() == image.dev() && metadata.ino() == image.ino() {
        return Err("cannot import the open image into itself".into());
    }
    let handle = volume.create_file_with(parent, name, host_attributes(&metadata))?;
    let result = (|| -> Result<()> {
        let mut buffer = vec![0; 65_536];
        let size = metadata.len();
        let mut offset = 0;
        while offset < size {
            let Some(range) = host::data_range(&input, offset, size)? else {
                break;
            };
            offset = range.start;
            while offset < range.end {
                let wanted = (range.end - offset).min(buffer.len() as u64) as usize;
                let len = match input.read_at(&mut buffer[..wanted], offset) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if len == 0 {
                    return Err("source was truncated during import".into());
                }
                if buffer[..len].iter().any(|byte| *byte != 0) {
                    let mut written = 0;
                    while written < len {
                        let n = volume.write(
                            &handle,
                            offset + written as u64,
                            &buffer[written..len],
                        )?;
                        if n == 0 {
                            return Err("file write made no progress".into());
                        }
                        written += n;
                    }
                }
                offset += len as u64;
            }
        }
        if input.metadata()?.len() != size {
            return Err("source size changed during import".into());
        }
        volume.truncate(&handle, size)?;
        Ok(())
    })();
    let close = volume.close_handle(handle);
    result?;
    close?;
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
pub(super) fn put(image: &Path, source: &Path, destination: &OsStr) -> Result<()> {
    let path = names(destination)?;
    let (name, parents) = path
        .split_last()
        .ok_or("put requires a new destination name")?;
    let image_metadata = fs::metadata(image)?;
    let mut volume = Volume::open(open_writable(image)?)?;
    let parent = resolve(&mut volume, parents).map_err(|error| refuse(&mut volume, error))?;
    match volume.lookup(parent, name) {
        Ok(_) => {
            let error = "import destination already exists".into();
            return Err(refuse(&mut volume, error));
        }
        Err(carryfs_core::Error::NotFound) => {}
        Err(error) => return Err(refuse(&mut volume, error.into())),
    }
    volume.set_deferred_checkpoints(true)?;
    let mut pending = Some((source.to_path_buf(), parent, name.clone()));
    let mut stack: Vec<(fs::ReadDir, ObjectId)> = Vec::new();
    // Imported files and symlinks with other host names, by device and
    // inode, so those names link instead of copying.
    // ponytail: one entry per such host object in the tree.
    let mut linked = std::collections::HashMap::<(u64, u64), ObjectId>::new();
    let result = (|| -> Result<()> {
        loop {
            if let Some((source, parent, name)) = pending.take() {
                use std::os::unix::fs::MetadataExt;
                let metadata = fs::symlink_metadata(&source)?;
                let host = (metadata.dev(), metadata.ino());
                let shared = !metadata.is_dir() && metadata.nlink() > 1;
                if let Some(&object) = linked.get(&host).filter(|_| shared) {
                    volume.link(object, parent, name)?;
                } else if metadata.is_dir() {
                    let entries = fs::read_dir(&source)?;
                    let directory =
                        volume.create_directory_with(parent, name, host_attributes(&metadata))?;
                    stack.push((entries, directory));
                } else if metadata.is_file() {
                    import_file(&mut volume, &source, parent, name.clone(), &image_metadata)?;
                    if shared {
                        linked.insert(host, volume.lookup(parent, &name)?);
                    }
                } else if metadata.is_symlink() {
                    let target = fs::read_link(&source)?;
                    let object =
                        volume.create_symlink(parent, name, target.as_os_str().as_bytes())?;
                    if host_attributes(&metadata).hidden {
                        let handle = volume.retain_object(object)?;
                        let result = volume.set_attributes(
                            &handle,
                            AttributeChange {
                                hidden: Some(true),
                                ..Default::default()
                            },
                        );
                        volume.close_handle(handle)?;
                        result?;
                    }
                    if shared {
                        linked.insert(host, object);
                    }
                } else {
                    return Err(format!("unsupported import entry: {}", source.display()).into());
                }
            }
            let Some((entries, parent)) = stack.last_mut() else {
                break;
            };
            if let Some(entry) = entries.next() {
                let entry = entry?;
                let name = entry.file_name();
                pending = Some((
                    entry.path(),
                    *parent,
                    Name::parse(name.to_str().ok_or("import name is not UTF-8")?)?,
                ));
            } else {
                stack.pop();
            }
        }
        volume.eject()?;
        Ok(())
    })();
    result.map_err(|error| {
        let error = refuse(&mut volume, error);
        format!("import failed; partial destination may remain: {error}").into()
    })
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
)))]
pub(super) fn put(_: &Path, _: &Path, _: &OsStr) -> Result<()> {
    Err("offline import is implemented only on Linux, macOS, FreeBSD, and NetBSD".into())
}
