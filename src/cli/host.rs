//! Host operations used by offline transfer. All extraction creates are relative
//! to held directory descriptors and refuse existing entries.

use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::{File, FileTimes, OpenOptions, Permissions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path};
use std::rc::Rc;
use std::time::SystemTime;

use carryfs_core::{Attributes, Error, ExtractionSink, Name, ObjectKind, Result};

// Platform fcntl.h values and C mode_t types.
#[cfg(target_os = "linux")]
mod flags {
    pub const DIRECTORY: i32 = 0o200000;
    pub const NOFOLLOW: i32 = 0o400000;
    pub const CLOEXEC: i32 = 0o2000000;
    pub const CREATE: i32 = 0o100 | 0o200 | 1;
    pub const NONBLOCK: i32 = 0o4000;
    pub const IDENTITY: i32 = 0o10000000;
    pub type Mode = u32;
    pub type OpenMode = u32;
}
#[cfg(target_os = "macos")]
mod flags {
    pub const DIRECTORY: i32 = 0x00100000;
    pub const NOFOLLOW: i32 = 0x100;
    pub const CLOEXEC: i32 = 0x01000000;
    pub const CREATE: i32 = 0x200 | 0x800 | 1;
    pub const NONBLOCK: i32 = 4;
    pub const SYMLINK: i32 = 0x00200000;
    pub const IDENTITY: i32 = SYMLINK;
    pub type Mode = u16;
    pub type OpenMode = i32;
}
#[cfg(target_os = "freebsd")]
mod flags {
    pub const DIRECTORY: i32 = 0x00020000;
    pub const NOFOLLOW: i32 = 0x100;
    pub const CLOEXEC: i32 = 0x00100000;
    pub const CREATE: i32 = 0x200 | 0x800 | 1;
    pub const NONBLOCK: i32 = 4;
    pub const IDENTITY: i32 = 0x00400000;
    pub type Mode = u16;
    pub type OpenMode = i32;
}
#[cfg(target_os = "netbsd")]
mod flags {
    pub const DIRECTORY: i32 = 0x00200000;
    pub const NOFOLLOW: i32 = 0x100;
    pub const CLOEXEC: i32 = 0x00400000;
    pub const CREATE: i32 = 0x200 | 0x800 | 1;
    pub const NONBLOCK: i32 = 4;
    pub type Mode = u32;
    pub type OpenMode = u32;
}
use flags::*;

unsafe extern "C" {
    fn openat(dirfd: i32, path: *const std::ffi::c_char, flags: i32, ...) -> i32;
    fn mkdirat(dirfd: i32, path: *const std::ffi::c_char, mode: Mode) -> i32;
    fn symlinkat(target: *const std::ffi::c_char, dirfd: i32, path: *const std::ffi::c_char)
    -> i32;
    fn linkat(
        olddirfd: i32,
        oldpath: *const std::ffi::c_char,
        newdirfd: i32,
        newpath: *const std::ffi::c_char,
        flags: i32,
    ) -> i32;
    fn unlinkat(dirfd: i32, path: *const std::ffi::c_char, flags: i32) -> i32;
    #[cfg(target_os = "macos")]
    fn fchflags(fd: i32, flags: u32) -> i32;
}

/// The BSD flag Finder hides an object by.
#[cfg(target_os = "macos")]
pub(super) const UF_HIDDEN: u32 = 0x8000;

type StoredAttributes = (u32, bool, SystemTime);

/// Give an extracted object its stored mode and modification time, and on
/// macOS its hidden flag.
fn restore(file: &File, (mode, hidden, modified): StoredAttributes) -> Result<()> {
    file.set_times(FileTimes::new().set_modified(modified))
        .map_err(|e| io_error("restore extracted times", e))?;
    file.set_permissions(Permissions::from_mode(mode))
        .map_err(|e| io_error("restore extracted mode", e))?;
    #[cfg(target_os = "macos")]
    // SAFETY: fchflags takes an open descriptor and no pointers.
    if hidden && unsafe { fchflags(file.as_raw_fd(), UF_HIDDEN) } != 0 {
        return Err(io_error(
            "restore extracted hidden flag",
            io::Error::last_os_error(),
        ));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = hidden;
    Ok(())
}

fn io_error(operation: &'static str, source: io::Error) -> Error {
    Error::Io { operation, source }
}

fn component(name: &OsStr) -> Result<CString> {
    if name.as_bytes().contains(&b'/') || name == "." || name == ".." || name.is_empty() {
        return Err(Error::InvalidInput("expected one normal path component"));
    }
    CString::new(name.as_bytes()).map_err(|_| Error::InvalidInput("NUL in host path"))
}

fn open_at(parent: &File, name: &CString, flags: i32) -> Result<File> {
    // macOS rejects O_NOFOLLOW with O_SYMLINK, which opens the link itself.
    #[cfg(target_os = "macos")]
    let flags = if flags & SYMLINK != 0 {
        flags
    } else {
        flags | NOFOLLOW
    };
    #[cfg(not(target_os = "macos"))]
    let flags = flags | NOFOLLOW;
    // SAFETY: parent is live, name is NUL-terminated, and the variadic mode
    // uses the target's promoted C integer type.
    let fd = unsafe {
        openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | CLOEXEC,
            0o600 as OpenMode,
        )
    };
    if fd < 0 {
        return Err(io_error(
            "open relative host entry",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: openat returned a new descriptor; File becomes its sole owner.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn open_source(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(path)
        .map_err(|e| io_error("open import source", e))?;
    if !file
        .metadata()
        .map_err(|e| io_error("inspect import source", e))?
        .is_file()
    {
        return Err(Error::InvalidInput("import source is not a regular file"));
    }
    Ok(file)
}

/// The next host data extent, or a sequential range on filesystems without sparse seeks.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
pub(super) fn data_range(
    file: &File,
    offset: u64,
    size: u64,
) -> io::Result<Option<std::ops::Range<u64>>> {
    let seek = |offset: u64, whence| -> io::Result<u64> {
        let offset = libc::off_t::try_from(offset).map_err(io::Error::other)?;
        // SAFETY: the file descriptor remains open during lseek.
        let result = unsafe { libc::lseek(file.as_raw_fd(), offset, whence) };
        u64::try_from(result).map_err(|_| io::Error::last_os_error())
    };
    let unsupported = |e: &io::Error| {
        e.raw_os_error() == Some(libc::EINVAL) || e.kind() == io::ErrorKind::Unsupported
    };
    let start = match seek(offset, libc::SEEK_DATA) {
        Ok(start) if start >= size => return Ok(None),
        Ok(start) if start >= offset => start,
        Ok(_) => return Err(io::Error::other("sparse seek moved backwards")),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Ok(None),
        Err(e) if unsupported(&e) => return Ok(Some(offset..size)),
        Err(e) => return Err(e),
    };
    match seek(start, libc::SEEK_HOLE) {
        Ok(end) if end > start => Ok(Some(start..end.min(size))),
        Ok(_) => Err(io::Error::other("sparse seek made no progress")),
        Err(e) if unsupported(&e) => Ok(Some(start..size)),
        Err(e) => Err(e),
    }
}

/// NetBSD has no sparse seeks; read the rest of the file sequentially.
#[cfg(target_os = "netbsd")]
pub(super) fn data_range(
    _: &File,
    offset: u64,
    size: u64,
) -> io::Result<Option<std::ops::Range<u64>>> {
    Ok(Some(offset..size))
}

pub(super) struct Sink {
    parent: Rc<File>,
    name: CString,
    // Root followed by the currently visited ancestors, each with the
    // attributes to restore once its entries exist. Completed branches are dropped when
    // traversal returns to a shallower path.
    directories: Vec<(Rc<File>, Option<StoredAttributes>)>,
    link_parents: Vec<(Rc<File>, StoredAttributes)>,
    /// Created entries whose objects have other names, by path, so a later
    /// link reaches only the object extraction wrote.
    held: HashMap<Vec<Vec<u8>>, Held>,
}

/// An extracted object held by a descriptor or a private symlink pin, so its
/// inode cannot be freed and reused while later names may link to it.
struct Held {
    _object: File,
    #[cfg(target_os = "netbsd")]
    _pin: Option<SymlinkPin>,
    parent: Rc<File>,
    name: CString,
    identity: (u64, u64),
    /// Names still to link before the descriptor can close.
    remaining: u32,
}

// ponytail: at most this many objects are held at once; later names of other
// objects are copied. Raise it, or hold fewer per object, if link farms need more.
const MAX_HELD: usize = 128;

impl Held {
    fn new(object: File, parent: Rc<File>, name: CString, links: u32) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = object
            .metadata()
            .map_err(|e| io_error("inspect extracted entry", e))?;
        Ok(Self {
            _object: object,
            #[cfg(target_os = "netbsd")]
            _pin: None,
            parent,
            name,
            identity: (metadata.dev(), metadata.ino()),
            remaining: links - 1,
        })
    }
}

/// The device and inode `name` in `directory` names, without following it.
#[cfg(not(any(target_os = "netbsd", target_os = "macos")))]
fn identity(directory: &File, name: &CString) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = open_at(directory, name, IDENTITY)?
        .metadata()
        .map_err(|e| io_error("inspect extracted entry", e))?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(any(target_os = "netbsd", target_os = "macos"))]
fn identity(directory: &File, name: &CString) -> Result<(u64, u64)> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the directory and name are live; fstatat initializes metadata
    // on success, without following a symlink.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io_error(
            "inspect extracted entry",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: fstatat succeeded and initialized the complete stat value.
    let metadata = unsafe { metadata.assume_init() };
    #[cfg(target_os = "macos")]
    let device = metadata.st_dev as u64;
    #[cfg(target_os = "netbsd")]
    let device = metadata.st_dev;
    Ok((device, metadata.st_ino))
}

/// NetBSD cannot open a symlink itself. A private sibling directory holds an
/// extra hard link instead, preventing inode reuse during extraction.
#[cfg(target_os = "netbsd")]
struct Pins {
    parent: File,
    name: CString,
    directory: File,
}

#[cfg(target_os = "netbsd")]
fn pin_name() -> CString {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    CString::new(format!(
        ".carryfs-links-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
    .unwrap()
}

#[cfg(target_os = "netbsd")]
impl Pins {
    fn new(parent: &File) -> Result<Self> {
        let parent = parent
            .try_clone()
            .map_err(|e| io_error("hold extraction parent", e))?;
        loop {
            let name = pin_name();
            // SAFETY: the directory and name are live; the new directory is private.
            if unsafe { mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
                let directory = match open_at(&parent, &name, DIRECTORY) {
                    Ok(directory) => directory,
                    Err(error) => {
                        // SAFETY: this removes only the empty directory just created.
                        if unsafe {
                            unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR)
                        } != 0
                        {
                            eprintln!(
                                "carryfs: removing failed extraction pin directory: {}",
                                io::Error::last_os_error()
                            );
                        }
                        return Err(error);
                    }
                };
                return Ok(Self {
                    parent,
                    name,
                    directory,
                });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(io_error("create extraction pin directory", error));
            }
        }
    }
}

#[cfg(target_os = "netbsd")]
impl Drop for Pins {
    fn drop(&mut self) {
        // SAFETY: both the parent and the NUL-terminated name remain live.
        if unsafe {
            unlinkat(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                libc::AT_REMOVEDIR,
            )
        } != 0
        {
            eprintln!(
                "carryfs: removing extraction pin directory: {}",
                io::Error::last_os_error()
            );
        }
    }
}

#[cfg(target_os = "netbsd")]
struct SymlinkPin {
    pins: Pins,
    name: CString,
}

#[cfg(target_os = "netbsd")]
impl Drop for SymlinkPin {
    fn drop(&mut self) {
        // SAFETY: the held directory and NUL-terminated name remain live.
        if unsafe { unlinkat(self.pins.directory.as_raw_fd(), self.name.as_ptr(), 0) } != 0 {
            eprintln!(
                "carryfs: removing extraction symlink pin: {}",
                io::Error::last_os_error()
            );
        }
    }
}

fn path_key(path: &[Name]) -> Vec<Vec<u8>> {
    path.iter().map(|name| name.stored().to_vec()).collect()
}

impl Sink {
    pub(super) fn new(path: &Path) -> Result<Self> {
        let name = component(
            path.file_name()
                .ok_or(Error::InvalidInput("destination needs a new name"))?,
        )?;
        let parent_path = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut parent = File::open(if parent_path.is_absolute() { "/" } else { "." })
            .map_err(|e| io_error("open destination parent", e))?;
        for part in parent_path.components() {
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => parent = open_at(&parent, &component(name)?, DIRECTORY)?,
                _ => {
                    return Err(Error::InvalidInput(
                        "destination parent cannot contain '..' or a platform prefix",
                    ));
                }
            }
        }
        // Reject any existing root, including aliases of the source image.
        // The exclusive creation below repeats this check atomically.
        match open_at(&parent, &name, NONBLOCK) {
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(Error::InvalidInput("extraction destination already exists")),
        }
        Ok(Self {
            parent: Rc::new(parent),
            name,
            directories: Vec::new(),
            link_parents: Vec::new(),
            held: HashMap::new(),
        })
    }

    /// Restore the attributes of the directories still open. A directory gets
    /// them after its entries, which change its time and need it writable.
    pub(super) fn finish(mut self) -> Result<()> {
        self.held.clear();
        self.leave(0)
    }

    fn leave(&mut self, depth: usize) -> Result<()> {
        while self.directories.len() > depth {
            if let Some((directory, Some(stored))) = self.directories.pop() {
                if Rc::strong_count(&directory) > 1 {
                    self.link_parents.push((directory, stored));
                } else {
                    restore(&directory, stored)?;
                }
            }
        }
        // A later name may still need search permission on its source parent.
        let mut index = 0;
        while let Some((directory, stored)) = self.link_parents.get(index) {
            if Rc::strong_count(directory) == 1 {
                restore(directory, *stored)?;
                self.link_parents.swap_remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    fn stored(&self, attributes: &Attributes) -> Option<StoredAttributes> {
        (attributes.kind != ObjectKind::Symlink).then(|| {
            (
                u32::from(attributes.mode.bits()),
                attributes.hidden,
                attributes.modification.into(),
            )
        })
    }

    fn entry(&mut self, path: &[Name]) -> Result<(&Rc<File>, CString)> {
        self.leave(path.len())?;
        if let Some(name) = path.last() {
            let (parent, _) = self
                .directories
                .last()
                .ok_or(Error::InvalidInput("extraction parent was not created"))?;
            Ok((parent, component(OsStr::from_bytes(name.stored()))?))
        } else {
            Ok((&self.parent, self.name.clone()))
        }
    }
}

impl ExtractionSink for Sink {
    fn create_directory(&mut self, path: &[Name], attributes: &Attributes) -> Result<()> {
        let stored = self.stored(attributes);
        let (parent, name) = self.entry(path)?;
        // SAFETY: the directory descriptor and NUL-terminated component remain
        // live for this call. Mode has the target's mode_t representation.
        if unsafe { mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(io_error(
                "create extraction directory",
                io::Error::last_os_error(),
            ));
        }
        let directory = open_at(parent, &name, DIRECTORY)?;
        self.directories.push((Rc::new(directory), stored));
        Ok(())
    }

    fn create_file(&mut self, path: &[Name], attributes: &Attributes) -> Result<File> {
        let stored = self.stored(attributes);
        let hold = attributes.links > 1 && self.held.len() < MAX_HELD;
        let (parent, name) = self.entry(path)?;
        let file = open_at(parent, &name, CREATE)?;
        if hold {
            let object = file
                .try_clone()
                .map_err(|e| io_error("hold extracted file", e))?;
            let held = Held::new(object, Rc::clone(parent), name, attributes.links)?;
            self.held.insert(path_key(path), held);
        }
        // Extraction writes through this descriptor, which the mode does not
        // limit once open.
        if let Some(stored) = stored {
            restore(&file, stored)?;
        }
        Ok(file)
    }

    fn create_symlink(
        &mut self,
        path: &[Name],
        target: &[u8],
        attributes: &Attributes,
    ) -> Result<()> {
        let hidden = attributes.hidden;
        let hold = attributes.links > 1 && self.held.len() < MAX_HELD;
        let (parent, name) = self.entry(path)?;
        let target =
            CString::new(target).map_err(|_| Error::InvalidInput("NUL in symlink target"))?;
        // SAFETY: the directory descriptor and both NUL-terminated strings
        // remain live for this call. symlinkat refuses an existing entry.
        if unsafe { symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(io_error(
                "create extraction symlink",
                io::Error::last_os_error(),
            ));
        }
        let time = |nanos| libc::timespec {
            tv_sec: attributes.modification.seconds() as _,
            tv_nsec: nanos,
        };
        let times = [
            time(libc::UTIME_OMIT),
            time(attributes.modification.nanos() as _),
        ];
        // SAFETY: the directory, the name, and both times are live for the call.
        if unsafe {
            libc::utimensat(
                parent.as_raw_fd(),
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io_error(
                "restore extracted times",
                io::Error::last_os_error(),
            ));
        }
        #[cfg(target_os = "macos")]
        if hidden {
            // O_SYMLINK opens the link itself, including a dangling link.
            let link = open_at(parent, &name, SYMLINK)?;
            // SAFETY: fchflags takes an open descriptor and no pointers.
            if unsafe { fchflags(link.as_raw_fd(), UF_HIDDEN) } != 0 {
                return Err(io_error(
                    "restore extracted hidden flag",
                    io::Error::last_os_error(),
                ));
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = hidden;
        #[cfg(target_os = "netbsd")]
        if hold {
            let object_identity = identity(parent, &name)?;
            let parent = Rc::clone(parent);
            let pins = Pins::new(&self.parent)?;
            let pin_name = pin_name();
            // SAFETY: both directories and names are live. Flags 0 pins the
            // symlink itself, including a dangling link.
            if unsafe {
                linkat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    pins.directory.as_raw_fd(),
                    pin_name.as_ptr(),
                    0,
                )
            } != 0
            {
                let error = io::Error::last_os_error();
                return Err(io_error("pin extracted symlink", error));
            }
            let pin = SymlinkPin {
                pins,
                name: pin_name,
            };
            if identity(&pin.pins.directory, &pin.name)? != object_identity {
                return Err(Error::InvalidInput("extracted symlink was replaced"));
            }
            self.held.insert(
                path_key(path),
                Held {
                    _object: pin
                        .pins
                        .directory
                        .try_clone()
                        .map_err(|e| io_error("hold pinned symlink", e))?,
                    _pin: Some(pin),
                    parent,
                    name,
                    identity: object_identity,
                    remaining: attributes.links - 1,
                },
            );
        }
        // An object not held has its later names extracted as copies.
        #[cfg(not(target_os = "netbsd"))]
        if hold && let Ok(object) = open_at(parent, &name, IDENTITY) {
            let held = Held::new(object, Rc::clone(parent), name, attributes.links)?;
            self.held.insert(path_key(path), held);
        }
        Ok(())
    }

    fn create_link(&mut self, path: &[Name], existing: &[Name]) -> Result<()> {
        self.link_entry(path, existing).inspect_err(|error| {
            let path = path.iter().map(|name| String::from_utf8_lossy(name.stored())).collect::<Vec<_>>().join("/");
            match error {
                Error::Io { source, .. } if source.kind() == io::ErrorKind::Unsupported => {
                    eprintln!("carryfs: destination does not support linking {path:?}; trying a separate copy");
                }
                _ => eprintln!("carryfs: could not link {path:?}: {error}; trying a separate copy"),
            }
        })
    }
}

impl Sink {
    fn link_entry(&mut self, path: &[Name], existing: &[Name]) -> Result<()> {
        let key = path_key(existing);
        let held = self
            .held
            .get(&key)
            .ok_or(Error::InvalidInput("no extracted object to link"))?;
        let created = held.identity;
        let existing_parent = Rc::clone(&held.parent);
        let existing_name = held.name.clone();
        // Another process may have replaced the first name since extraction
        // wrote it; link only the object extraction verified.
        if identity(&existing_parent, &existing_name)? != created {
            return Err(Error::InvalidInput("extracted entry was replaced"));
        }
        let (parent, name) = self.entry(path)?;
        // SAFETY: both directory descriptors and NUL-terminated names remain
        // live for this call. Flags 0 links a symlink itself.
        if unsafe {
            linkat(
                existing_parent.as_raw_fd(),
                existing_name.as_ptr(),
                parent.as_raw_fd(),
                name.as_ptr(),
                0,
            )
        } != 0
        {
            return Err(io_error(
                "create extraction link",
                io::Error::last_os_error(),
            ));
        }
        // A replacement between the check and the link shows here.
        if identity(parent, &name).ok() != Some(created) {
            // SAFETY: the directory descriptor and NUL-terminated name remain
            // live for this call.
            if unsafe { unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io_error(
                    "remove mislinked extraction entry",
                    io::Error::last_os_error(),
                ));
            }
            return Err(Error::InvalidInput("extracted entry was replaced"));
        }
        if let Some(held) = self.held.get_mut(&key) {
            held.remaining = held.remaining.saturating_sub(1);
            if held.remaining == 0 {
                self.held.remove(&key);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carryfs_core::{ObjectKind, ROOT, Timestamp};
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "carryfs-host-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn attributes() -> Attributes {
        let time = Timestamp::new(0, 0).unwrap();
        Attributes {
            kind: ObjectKind::Directory,
            size: 0,
            allocated_bytes: 0,
            parent: ROOT,
            links: 1,
            creation: time,
            modification: time,
            metadata_change: time,
            orphan: false,
            directory_link: None,
            mode: carryfs_core::Mode::DIRECTORY,
            hidden: false,
        }
    }

    #[test]
    fn extraction_rejects_existing_paths_aliases_and_symlink_parents() {
        let temp = Temp::new();
        let source = temp.0.join("source");
        std::fs::write(&source, b"source bytes").unwrap();
        assert!(Sink::new(&source).is_err());
        let alias = temp.0.join("hardlink");
        std::fs::hard_link(&source, &alias).unwrap();
        assert!(Sink::new(&alias).is_err());
        symlink(&source, temp.0.join("symlink")).unwrap();
        assert!(Sink::new(&temp.0.join("symlink")).is_err());
        symlink(&temp.0, temp.0.join("parent-link")).unwrap();
        assert!(Sink::new(&temp.0.join("parent-link/new")).is_err());
        assert_eq!(std::fs::read(&source).unwrap(), b"source bytes");
    }

    #[test]
    fn extraction_holds_parents_across_path_replacement() {
        let temp = Temp::new();
        let parent = temp.0.join("parent");
        let held = temp.0.join("held");
        let outside = temp.0.join("outside");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let mut sink = Sink::new(&parent.join("output")).unwrap();
        std::fs::rename(&parent, &held).unwrap();
        symlink(&outside, &parent).unwrap();
        sink.create_directory(&[], &attributes()).unwrap();
        let root = held.join("output");
        let pinned = held.join("renamed");
        std::fs::rename(&root, &pinned).unwrap();
        symlink(&outside, &root).unwrap();
        let child = [Name::parse("data").unwrap()];
        let mut file = sink.create_file(&child, &attributes()).unwrap();
        file.write_all(b"verified").unwrap();
        assert_eq!(std::fs::read(pinned.join("data")).unwrap(), b"verified");
        assert!(!outside.join("data").exists());
        assert!(!outside.join("output").exists());
        assert!(sink.create_file(&child, &attributes()).is_err());
    }

    #[test]
    fn extraction_links_retain_the_original_object_after_path_replacement() {
        let temp = Temp::new();
        let root = temp.0.join("output");
        let held = temp.0.join("held");
        let mut sink = Sink::new(&root).unwrap();
        sink.create_directory(&[], &attributes()).unwrap();
        let first = [Name::parse("first").unwrap()];
        let second = [Name::parse("second").unwrap()];
        let mut file = sink.create_file(&first, &attributes()).unwrap();
        file.write_all(b"verified").unwrap();
        drop(file);

        std::fs::rename(&root, &held).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("first"), b"unverified replacement").unwrap();
        // Refusing the link lets extraction copy verified bytes instead.
        if sink.create_link(&second, &first).is_ok() {
            assert_eq!(std::fs::read(held.join("second")).unwrap(), b"verified");
        }
    }

    #[cfg(target_os = "netbsd")]
    #[test]
    fn extraction_pins_dangling_symlinks_and_cleans_up_the_pins() {
        use std::os::unix::fs::MetadataExt;
        let temp = Temp::new();
        let root = temp.0.join("output");
        let linked = Attributes {
            kind: ObjectKind::Symlink,
            links: 2,
            ..attributes()
        };
        let mut sink = Sink::new(&root).unwrap();
        sink.create_directory(&[], &attributes()).unwrap();
        let first = [Name::parse("first").unwrap()];
        let second = [Name::parse("second").unwrap()];
        sink.create_symlink(&first, b"missing", &linked).unwrap();
        sink.create_link(&second, &first).unwrap();
        sink.finish().unwrap();
        let metadata = std::fs::symlink_metadata(root.join("first")).unwrap();
        assert_eq!(
            metadata.ino(),
            std::fs::symlink_metadata(root.join("second"))
                .unwrap()
                .ino()
        );
        assert_eq!(metadata.nlink(), 2);
        assert_eq!(
            std::fs::read_link(root.join("second")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 1);
    }

    #[test]
    fn extraction_links_only_the_object_it_wrote() {
        use std::os::unix::fs::MetadataExt;
        let linked = Attributes {
            kind: ObjectKind::File,
            links: 2,
            mode: carryfs_core::Mode::from_host(0),
            ..attributes()
        };
        let temp = Temp::new();
        let root = temp.0.join("output");
        let mut sink = Sink::new(&root).unwrap();
        sink.create_directory(&[], &attributes()).unwrap();
        let name = |text: &str| [Name::parse(text).unwrap()];
        sink.create_file(&name("first"), &linked)
            .unwrap()
            .write_all(b"verified")
            .unwrap();
        sink.create_link(&name("second"), &name("first")).unwrap();
        let inode = |file: &str| std::fs::metadata(root.join(file)).unwrap().ino();
        assert_eq!(inode("first"), inode("second"));
        // Its last name is linked, so the object is no longer held open.
        assert!(sink.held.is_empty());

        // A replaced first name is refused, leaving no entry behind. The held
        // object keeps its inode from being reused by the replacement.
        sink.create_file(&name("third"), &linked).unwrap();
        std::fs::remove_file(root.join("third")).unwrap();
        std::fs::write(root.join("third"), b"unverified").unwrap();
        assert!(sink.create_link(&name("fourth"), &name("third")).is_err());
        assert!(!root.join("fourth").exists());
        // A name with no recorded object is refused too.
        assert!(sink.create_link(&name("fifth"), &name("missing")).is_err());
    }

    #[test]
    fn extraction_can_link_out_of_a_directory_without_search_permission() {
        use std::os::unix::fs::MetadataExt;

        let temp = Temp::new();
        let root = temp.0.join("output");
        let mut sink = Sink::new(&root).unwrap();
        let directory = Name::parse("locked").unwrap();
        let first = [directory.clone(), Name::parse("first").unwrap()];
        let second = [Name::parse("second").unwrap()];
        let linked = Attributes {
            kind: ObjectKind::File,
            links: 2,
            ..attributes()
        };
        let locked = Attributes {
            mode: carryfs_core::Mode::from_host(0),
            ..attributes()
        };
        sink.create_directory(&[], &attributes()).unwrap();
        sink.create_directory(&[directory], &locked).unwrap();
        sink.create_file(&first, &linked)
            .unwrap()
            .write_all(b"shared")
            .unwrap();
        let linked = sink.create_link(&second, &first);
        let finished = sink.finish();

        let metadata = std::fs::metadata(root.join("locked")).unwrap();
        std::fs::set_permissions(root.join("locked"), Permissions::from_mode(0o700)).unwrap();
        linked.unwrap();
        finished.unwrap();
        assert_eq!(metadata.mode() & 0o777, 0);
        assert_eq!(
            std::fs::metadata(root.join("second")).unwrap().ino(),
            std::fs::metadata(root.join("locked/first")).unwrap().ino()
        );
    }

    #[test]
    fn extraction_refuses_entries_inserted_after_preflight() {
        let temp = Temp::new();
        let output = temp.0.join("output");
        let mut sink = Sink::new(&output).unwrap();
        std::fs::write(&output, b"late entry").unwrap();
        assert!(sink.create_file(&[], &attributes()).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"late entry");
        let mut sink = Sink::new(&temp.0.join("tree")).unwrap();
        sink.create_directory(&[], &attributes()).unwrap();
        symlink(&output, temp.0.join("tree/data")).unwrap();
        assert!(
            sink.create_file(&[Name::parse("data").unwrap()], &attributes())
                .is_err()
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"late entry");
    }
}
