//! Async wrappers over [`aelita_absolute_path::link`] for OS symbolic link,
//! Windows NTFS junction, and Windows `.lnk` (MS-SHLLINK) resolution and disclosure.

use std::path::Path;

use aelita_absolute_path::link;
use tokio::task::spawn_blocking;

pub use aelita_absolute_path::link::{
    BrokenLinkInfo, LnkTargetInfo, OsLinkInfo, is_windows_lnk, parse_windows_lnk_target,
};

/// Detect whether `logical` itself or any workspace-local ancestor directory is
/// an OS symbolic link or Windows NTFS junction, returning a factual disclosure note.
pub async fn detect_os_link_info(
    cwd: &Path,
    logical: &Path,
    canonical: &Path,
    display: &Path,
) -> Option<String> {
    let cwd = cwd.to_path_buf();
    let logical = logical.to_path_buf();
    let canonical = canonical.to_path_buf();
    let display = display.to_path_buf();
    match spawn_blocking(move || link::detect_os_link_info(&cwd, &logical, &canonical, &display))
        .await
    {
        Ok(result) => result,
        Err(_err) => None,
    }
}

/// Check whether a `NotFound` path is a broken OS symlink or traverses a broken directory link.
pub async fn detect_broken_link_message(
    cwd: &Path,
    logical: &Path,
    display: &Path,
) -> Option<String> {
    let cwd = cwd.to_path_buf();
    let logical = logical.to_path_buf();
    let display = display.to_path_buf();
    match spawn_blocking(move || link::detect_broken_link_message(&cwd, &logical, &display)).await {
        Ok(result) => result,
        Err(_err) => None,
    }
}
