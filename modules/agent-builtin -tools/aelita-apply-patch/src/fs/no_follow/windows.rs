use crate::fs::regular_file;
use std::ffi::{OsStr, c_void};
use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Write};
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;
use tokio::task;

type Handle = *mut c_void;
type NtStatus = i32;

const INVALID_HANDLE_VALUE: Handle = -1_isize as Handle;
const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
const OBJ_DONT_REPARSE: u32 = 0x0000_1000;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_OPEN_IF: u32 = 3;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const FILE_WRITE_DATA: u32 = 0x0002;
const FILE_TRAVERSE: u32 = 0x0020;
const FILE_GENERIC_READ: u32 = 0x0012_0089;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const FILE_SHARE_DELETE: u32 = 0x0000_0004;
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const STATUS_REPARSE_POINT_ENCOUNTERED: NtStatus = 0xC000_050B_u32 as i32;
const SECURITY_IDENTIFICATION: i32 = 1;
const SECURITY_STATIC_TRACKING: u8 = 0;
const FILE_DISPOSITION_INFO_CLASS: i32 = 4;
const VOLUME_NAME_NT: u32 = 0x0002;
const DOS_DRIVE_ROOT_LEN: usize = r"\??\C:\".len();

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct SecurityQualityOfService {
    length: u32,
    impersonation_level: i32,
    context_tracking_mode: u8,
    effective_only: u8,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: Handle,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const c_void,
}

#[repr(C)]
union IoStatusBlock0 {
    status: NtStatus,
    pointer: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    anonymous: IoStatusBlock0,
    information: usize,
}

#[repr(C)]
struct FileDispositionInfo {
    delete_file: u8,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut Handle,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> NtStatus;

    fn RtlNtStatusToDosError(status: NtStatus) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetFileInformationByHandle(
        hfile: Handle,
        file_information_class: i32,
        lp_file_information: *const c_void,
        dw_buffer_size: u32,
    ) -> i32;

    fn GetFinalPathNameByHandleW(
        hfile: Handle,
        lpsz_file_path: *mut u16,
        cch_file_path: u32,
        dw_flags: u32,
    ) -> u32;
}

fn nt_path(path: &Path) -> io::Result<Vec<u16>> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "no-follow filesystem operations require an absolute path",
        ));
    }

    let (prefix, source_offset) = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => ("\\??\\", 0),
            Prefix::VerbatimDisk(_) => ("\\??\\", 4),
            Prefix::UNC(_, _) => ("\\??\\UNC\\", 2),
            Prefix::VerbatimUNC(_, _) => ("\\??\\UNC\\", 8),
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "no-follow filesystem operations require a local disk or UNC path",
                ));
            }
        },
        _ => {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "no-follow filesystem operations require an absolute Windows path",
            ));
        }
    };

    let mut result: Vec<u16> = OsStr::new(prefix).encode_wide().collect();
    result.extend(path.as_os_str().encode_wide().skip(source_offset).map(
        |unit| {
            if unit == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                unit
            }
        },
    ));
    result.push(0);
    Ok(result)
}

fn open_handle(
    path: &Path,
    desired_access: u32,
    create_disposition: u32,
    create_options: u32,
) -> io::Result<OwnedHandle> {
    let mut name = nt_path(path)?;
    if let Some(handle) = open_nt_handle(
        &mut name,
        None,
        desired_access,
        create_disposition,
        create_options,
        OBJ_DONT_REPARSE,
        SHARE_ALL,
    )? {
        return Ok(handle);
    }

    if matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return open_relative_to_volume(
            &mut name,
            desired_access,
            create_disposition,
            create_options,
            SHARE_ALL,
        );
    }
    Err(reparse_error())
}

fn open_relative_to_volume(
    name: &mut [u16],
    desired_access: u32,
    create_disposition: u32,
    create_options: u32,
    share_access: u32,
) -> io::Result<OwnedHandle> {
    if name.len() < DOS_DRIVE_ROOT_LEN {
        return Err(reparse_error());
    }
    let mut root_name = name[..DOS_DRIVE_ROOT_LEN].to_vec();
    root_name.push(0);
    let root = open_volume_root(&mut root_name)?;
    open_nt_handle(
        &mut name[DOS_DRIVE_ROOT_LEN..],
        Some(&root),
        desired_access,
        create_disposition,
        create_options,
        OBJ_DONT_REPARSE,
        share_access,
    )?
    .ok_or_else(reparse_error)
}

fn open_volume_root(name: &mut [u16]) -> io::Result<OwnedHandle> {
    let handle = open_nt_handle(
        name,
        None,
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
        FILE_OPEN,
        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        0,
        SHARE_ALL,
    )?
    .ok_or_else(reparse_error)?;
    let root = File::from(handle);
    let metadata = root.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(reparse_error());
    }

    let mut volume_name = [0_u16; 128];
    // SAFETY: `root` owns a valid handle and `volume_name` is a writable UTF-16 buffer of `volume_name.len()` units.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            root.as_raw_handle(),
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
            VOLUME_NAME_NT,
        )
    } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= volume_name.len() || !is_local_volume_root(&volume_name[..length]) {
        return Err(reparse_error());
    }
    Ok(root.into())
}

fn is_local_volume_root(name: &[u16]) -> bool {
    String::from_utf16(name).is_ok_and(|name| {
        name.strip_prefix(r"\Device\HarddiskVolume")
            .and_then(|suffix| suffix.strip_suffix('\\'))
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn reparse_error() -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, "path contains a reparse point")
}

fn open_nt_handle(
    path: &mut [u16],
    root_directory: Option<&OwnedHandle>,
    desired_access: u32,
    create_disposition: u32,
    create_options: u32,
    attributes: u32,
    share_access: u32,
) -> io::Result<Option<OwnedHandle>> {
    let maximum_length = u16::try_from(size_of_val(path)).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("filesystem path is too long: {err}"),
        )
    })?;
    let object_name = UnicodeString {
        length: maximum_length - size_of::<u16>() as u16,
        maximum_length,
        buffer: path.as_mut_ptr(),
    };
    let security_quality_of_service = SecurityQualityOfService {
        length: size_of::<SecurityQualityOfService>() as u32,
        impersonation_level: SECURITY_IDENTIFICATION,
        context_tracking_mode: SECURITY_STATIC_TRACKING,
        effective_only: 1,
    };
    let object_attributes = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: root_directory.map_or(ptr::null_mut(), AsRawHandle::as_raw_handle),
        object_name: &object_name,
        attributes: OBJ_CASE_INSENSITIVE | attributes,
        security_descriptor: ptr::null(),
        security_quality_of_service: (&raw const security_quality_of_service).cast(),
    };
    let mut io_status_block = IoStatusBlock {
        anonymous: IoStatusBlock0 { status: 0 },
        information: 0,
    };
    let mut handle = ptr::null_mut();
    // SAFETY: all pointers passed to `NtCreateFile` remain valid for the synchronous call duration.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access | SYNCHRONIZE_ACCESS,
            &object_attributes,
            &mut io_status_block,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            share_access,
            create_disposition,
            create_options | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status == STATUS_REPARSE_POINT_ENCOUNTERED {
        return Ok(None);
    }
    if status < 0 {
        // SAFETY: `RtlNtStatusToDosError` accepts any NTSTATUS value without side effects.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::other(
            "NtCreateFile returned an invalid filesystem handle",
        ));
    }

    // SAFETY: `NtCreateFile` returned a valid owned kernel handle.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

fn open_entry(path: &Path) -> io::Result<File> {
    let handle = open_handle(path, FILE_READ_ATTRIBUTES, FILE_OPEN, 0)?;
    Ok(File::from(handle))
}

fn validate_regular_file(file: &File, path: &Path) -> io::Result<()> {
    if !regular_file::is_disk_file(file) || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("path `{}` is not a file", path.display()),
        ));
    }
    Ok(())
}

pub(super) fn open_file_sync(path: &Path) -> io::Result<File> {
    let handle = open_handle(path, FILE_GENERIC_READ, FILE_OPEN, FILE_NON_DIRECTORY_FILE)?;
    let file = File::from(handle);
    validate_regular_file(&file, path)?;
    Ok(file)
}

pub(super) async fn write_file(path: PathBuf, contents: Vec<u8>) -> io::Result<()> {
    task::spawn_blocking(move || {
        let handle = open_handle(
            &path,
            FILE_READ_ATTRIBUTES | FILE_WRITE_DATA,
            FILE_OPEN_IF,
            FILE_NON_DIRECTORY_FILE,
        )?;
        let mut file = File::from(handle);
        validate_regular_file(&file, &path)?;
        file.set_len(0)?;
        file.write_all(&contents)
    })
    .await
    .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

pub(super) async fn metadata(path: PathBuf) -> io::Result<Metadata> {
    task::spawn_blocking(move || open_entry(&path)?.metadata())
        .await
        .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

fn create_directory_sync(path: &Path, recursive: bool) -> io::Result<()> {
    if !recursive {
        let _handle = open_handle(path, FILE_READ_ATTRIBUTES, FILE_CREATE, FILE_DIRECTORY_FILE)?;
        return Ok(());
    }

    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Normal(_)) {
            open_or_create_directory(&current)?;
        }
    }
    Ok(())
}

fn open_or_create_directory(path: &Path) -> io::Result<()> {
    match open_handle(path, FILE_READ_ATTRIBUTES, FILE_OPEN, FILE_DIRECTORY_FILE) {
        Ok(_handle) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match open_handle(path, FILE_READ_ATTRIBUTES, FILE_CREATE, FILE_DIRECTORY_FILE) {
                Ok(_handle) => Ok(()),
                Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {
                    let _handle = open_handle(
                        path,
                        FILE_READ_ATTRIBUTES,
                        FILE_OPEN,
                        FILE_DIRECTORY_FILE,
                    )?;
                    Ok(())
                }
                Err(create_err) => Err(create_err),
            }
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn create_directory(path: PathBuf, recursive: bool) -> io::Result<()> {
    task::spawn_blocking(move || create_directory_sync(&path, recursive))
        .await
        .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}

fn remove_sync(path: &Path, recursive: bool, force: bool) -> io::Result<()> {
    if recursive {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "recursive no-follow removal is unsupported",
        ));
    }

    let metadata = match open_entry(path).and_then(|file| file.metadata()) {
        Ok(metadata) => metadata,
        Err(error) if force && error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let create_options = if metadata.is_dir() {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    let handle = open_handle(path, DELETE, FILE_OPEN, create_options)?;
    let disposition = FileDispositionInfo { delete_file: 1 };
    // SAFETY: `handle` is an open handle with `DELETE` access and `disposition` matches `FileDispositionInfo`.
    let result = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FILE_DISPOSITION_INFO_CLASS,
            (&raw const disposition).cast(),
            size_of::<FileDispositionInfo>() as u32,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    drop(handle);
    Ok(())
}

pub(super) async fn remove(path: PathBuf, recursive: bool, force: bool) -> io::Result<()> {
    task::spawn_blocking(move || remove_sync(&path, recursive, force))
        .await
        .map_err(|error| io::Error::other(format!("filesystem task failed: {error}")))?
}
