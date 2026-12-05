use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::Path;

/// Opens a regular file for reading without blocking on Unix FIFOs or
/// impersonating Windows named pipe servers.
pub(crate) fn open_read_sync(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    configure_open(&mut options);

    let file = options.open(path)?;
    if !is_disk_file(&file) || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("path `{}` is not a file", path.display()),
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn configure_open(options: &mut OpenOptions) {
    options.custom_flags(libc::O_NONBLOCK);
}

#[cfg(windows)]
fn configure_open(options: &mut OpenOptions) {
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    options.security_qos_flags(SECURITY_IDENTIFICATION);
}

#[cfg(not(any(unix, windows)))]
fn configure_open(_options: &mut OpenOptions) {}

#[cfg(windows)]
pub(crate) fn is_disk_file(file: &impl AsRawHandle) -> bool {
    use std::ffi::c_void;

    const FILE_TYPE_DISK: u32 = 0x0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(hfile: *mut c_void) -> u32;
    }

    // SAFETY: `file` owns its raw handle for the duration of this call.
    unsafe { GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK }
}

#[cfg(not(windows))]
pub(crate) fn is_disk_file<T>(_file: &T) -> bool {
    true
}
