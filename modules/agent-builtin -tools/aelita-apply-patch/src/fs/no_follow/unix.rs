use crate::fs::FileMetadata;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use tokio::task;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn directory_access_flags() -> libc::c_int {
    libc::O_PATH
}

#[cfg(target_vendor = "apple")]
fn directory_access_flags() -> libc::c_int {
    libc::O_SEARCH
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn directory_access_flags() -> libc::c_int {
    libc::O_RDONLY
}

fn os_str_to_cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("path contains interior NUL byte: {err}"),
        )
    })
}

fn components(path: &Path) -> io::Result<Vec<OsString>> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "no-follow filesystem operations require an absolute path",
        ));
    }
    path.components()
        .filter_map(|component| match component {
            Component::RootDir => None,
            Component::Normal(component) => Some(Ok(component.to_os_string())),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                Some(Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "no-follow filesystem operations require a normalized path",
                )))
            }
        })
        .collect()
}

fn open_root() -> io::Result<OwnedFd> {
    let flags = directory_access_flags() | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: literal C string `"/"` is NUL-terminated and valid; returned fd is checked before wrapping.
    let fd = unsafe { libc::open(c"/".as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened, valid file descriptor owned by this call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_directory(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    let c_name = os_str_to_cstring(name)?;
    let flags = directory_access_flags() | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent` is a valid directory fd and `c_name` is NUL-terminated.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), c_name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened, valid file descriptor owned by this call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn parent(path: &Path) -> io::Result<(OwnedFd, OsString)> {
    let mut parts = components(path)?;
    let leaf = parts
        .pop()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path must name an entry"))?;
    let mut directory = open_root()?;
    for component in parts {
        directory = open_directory(&directory, &component)?;
    }
    Ok((directory, leaf))
}

fn open_writable(directory: &OwnedFd, leaf: &OsStr) -> io::Result<File> {
    let c_leaf = os_str_to_cstring(leaf)?;
    let flags = libc::O_WRONLY
        | libc::O_CREAT
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | libc::O_NOCTTY
        | libc::O_NONBLOCK;
    // SAFETY: `directory` is a valid directory fd and `c_leaf` is NUL-terminated; mode is passed for `O_CREAT`.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c_leaf.as_ptr(),
            flags,
            0o666 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened, valid file descriptor owned by this call.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn open_file_sync(path: &Path) -> io::Result<File> {
    let (directory, leaf) = parent(path)?;
    let c_leaf = os_str_to_cstring(&leaf)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `directory` is a valid directory fd and `c_leaf` is NUL-terminated.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), c_leaf.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened, valid file descriptor owned by this call.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok(file)
}

pub(super) async fn write_file(path: PathBuf, contents: Vec<u8>) -> io::Result<()> {
    task::spawn_blocking(move || {
        let (directory, leaf) = parent(&path)?;
        let mut file = open_writable(&directory, &leaf)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        file.set_len(0)?;
        file.write_all(&contents)
    })
    .await
    .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

fn stat_at_nofollow(directory: &OwnedFd, leaf: &OsStr) -> io::Result<libc::stat> {
    let c_leaf = os_str_to_cstring(leaf)?;
    let mut stat_buf = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `directory` is a valid fd, `c_leaf` is NUL-terminated, and `stat_buf` is valid writable memory.
    let rc = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            c_leaf.as_ptr(),
            stat_buf.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded and initialized `stat_buf`.
    Ok(unsafe { stat_buf.assume_init() })
}

fn fstat_fd(fd: &OwnedFd) -> io::Result<libc::stat> {
    let mut stat_buf = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is a valid file descriptor and `stat_buf` is valid writable memory.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), stat_buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and initialized `stat_buf`.
    Ok(unsafe { stat_buf.assume_init() })
}

fn stat_to_file_metadata(metadata: libc::stat) -> io::Result<FileMetadata> {
    let kind = metadata.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path contains a symbolic link",
        ));
    }
    Ok(FileMetadata {
        is_directory: kind == libc::S_IFDIR,
        is_file: kind == libc::S_IFREG,
        is_symlink: false,
        size: u64::try_from(metadata.st_size).unwrap_or(0),
        created_at_ms: created_at_ms(&metadata),
        modified_at_ms: unix_time_ms(metadata.st_mtime, metadata.st_mtime_nsec),
    })
}

#[cfg(target_vendor = "apple")]
fn created_at_ms(metadata: &libc::stat) -> i64 {
    unix_time_ms(metadata.st_birthtime, metadata.st_birthtime_nsec)
}

#[cfg(not(target_vendor = "apple"))]
fn created_at_ms(_metadata: &libc::stat) -> i64 {
    0
}

fn unix_time_ms(seconds: impl TryInto<i64>, nanoseconds: impl TryInto<i64>) -> i64 {
    let seconds = seconds.try_into().unwrap_or_default();
    let nanoseconds = nanoseconds.try_into().unwrap_or_default();
    seconds
        .saturating_mul(1_000)
        .saturating_add(nanoseconds / 1_000_000)
}

fn metadata_sync(path: &Path) -> io::Result<FileMetadata> {
    let parts = components(path)?;
    if parts.is_empty() {
        let root_fd = open_root()?;
        let stat_buf = fstat_fd(&root_fd)?;
        stat_to_file_metadata(stat_buf)
    } else {
        let (directory, leaf) = parent(path)?;
        let stat_buf = stat_at_nofollow(&directory, &leaf)?;
        stat_to_file_metadata(stat_buf)
    }
}

pub(super) async fn metadata(path: PathBuf) -> io::Result<FileMetadata> {
    task::spawn_blocking(move || metadata_sync(&path))
        .await
        .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

fn mkdir_at(directory: &OwnedFd, name: &OsStr) -> io::Result<()> {
    let c_name = os_str_to_cstring(name)?;
    // SAFETY: `directory` is a valid directory fd and `c_name` is NUL-terminated.
    let rc = unsafe { libc::mkdirat(directory.as_raw_fd(), c_name.as_ptr(), 0o777) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) async fn create_directory(path: PathBuf, recursive: bool) -> io::Result<()> {
    task::spawn_blocking(move || {
        let parts = components(&path)?;
        if parts.is_empty() && !recursive {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "directory already exists",
            ));
        }
        let mut directory = open_root()?;
        for (index, component) in parts.iter().enumerate() {
            let is_leaf = index + 1 == parts.len();
            if !recursive && is_leaf {
                mkdir_at(&directory, component)?;
                return Ok(());
            }
            match open_directory(&directory, component) {
                Ok(next) => directory = next,
                Err(error) if recursive && error.kind() == ErrorKind::NotFound => {
                    match mkdir_at(&directory, component) {
                        Ok(()) => {}
                        Err(mkdir_err) if mkdir_err.kind() == ErrorKind::AlreadyExists => {}
                        Err(mkdir_err) => return Err(mkdir_err),
                    }
                    directory = open_directory(&directory, component)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

pub(super) async fn remove(path: PathBuf, recursive: bool, force: bool) -> io::Result<()> {
    task::spawn_blocking(move || {
        if recursive {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "recursive no-follow removal is unsupported",
            ));
        }
        let (directory, leaf) = match parent(&path) {
            Ok(value) => value,
            Err(error) if force && error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let stat_buf = match stat_at_nofollow(&directory, &leaf) {
            Ok(stat_buf) => stat_buf,
            Err(error) if force && error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let kind = stat_buf.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "path contains a symbolic link",
            ));
        }
        let flags = if kind == libc::S_IFDIR {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        let c_leaf = os_str_to_cstring(&leaf)?;
        // SAFETY: `directory` is a valid directory fd and `c_leaf` is NUL-terminated.
        let rc = unsafe { libc::unlinkat(directory.as_raw_fd(), c_leaf.as_ptr(), flags) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
    .await
    .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}
