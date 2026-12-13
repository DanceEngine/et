use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use aelita_absolute_path::AbsolutePathBuf;

use crate::{WorkspaceError, WorkspaceLocation};

const GIT_MARKER: &str = ".git";
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;
pub const DEFAULT_PROJECT_ROOT_MARKERS: &[&str] = &[GIT_MARKER];

pub(crate) struct Discovery {
    pub(crate) home: AbsolutePathBuf,
    markers: Vec<String>,
}

impl Discovery {
    pub(crate) fn new(home: &AbsolutePathBuf, markers: &[&str]) -> Result<Self, WorkspaceError> {
        for &marker in markers {
            let name = Path::new(marker);
            if name.file_name() != Some(name.as_os_str()) {
                return Err(WorkspaceError::InvalidRootMarker(marker.to_owned()));
            }
        }
        Ok(Self {
            home: canonical_directory(home)?,
            markers: markers.iter().map(|&name| name.to_owned()).collect(),
        })
    }

    pub(crate) fn protected(&self, path: &Path) -> bool {
        path.parent().is_none() || path == self.home.as_path()
    }

    pub(crate) fn project_marker(&self, path: &Path, git: bool) -> Result<bool, WorkspaceError> {
        for marker in &self.markers {
            let present = if marker == GIT_MARKER {
                git
            } else {
                entry(&path.join(marker))?.is_some()
            };
            if present {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn resolve(
        &self,
        directory: &AbsolutePathBuf,
    ) -> Result<WorkspaceLocation, WorkspaceError> {
        let cwd = canonical_directory(directory)?;
        if !self.markers.is_empty() {
            // 嵌套 Git 仓即使未配置为项目根，也会截断对父项目的搜索。
            for ancestor in cwd.as_path().ancestors().take_while(|p| !self.protected(p)) {
                let git = git_boundary(ancestor)?;
                if self.project_marker(ancestor, git)? {
                    return location(absolute(ancestor)?);
                }
                if git {
                    break;
                }
            }
        }
        location(cwd)
    }
}

fn location(root: AbsolutePathBuf) -> Result<WorkspaceLocation, WorkspaceError> {
    let main_repository = main_repository(&root)?;
    Ok(WorkspaceLocation {
        root,
        main_repository,
    })
}

pub(crate) fn canonical(path: &AbsolutePathBuf) -> Result<AbsolutePathBuf, WorkspaceError> {
    path.canonicalize().map_err(|error| io_error(path, error))
}

pub(crate) fn canonical_directory(
    path: &AbsolutePathBuf,
) -> Result<AbsolutePathBuf, WorkspaceError> {
    let directory = canonical(path)?;
    if fs::metadata(&directory)
        .map_err(|error| io_error(&directory, error))?
        .is_dir()
    {
        return Ok(directory);
    }
    Err(io_error(
        directory,
        io::Error::new(io::ErrorKind::NotADirectory, "需要目录"),
    ))
}

pub(crate) fn absolute(path: &Path) -> Result<AbsolutePathBuf, WorkspaceError> {
    AbsolutePathBuf::from_absolute_path_checked(path).map_err(|error| io_error(path, error))
}

pub(crate) fn io_error(path: impl AsRef<Path>, error: io::Error) -> WorkspaceError {
    WorkspaceError::Io(path.as_ref().to_path_buf(), error)
}

fn absent(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.kind() == io::ErrorKind::NotADirectory
}

pub(crate) fn entry(path: &Path) -> Result<Option<Metadata>, WorkspaceError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(io_error(path, error)),
    }
}

pub(crate) fn git_boundary(directory: &Path) -> Result<bool, WorkspaceError> {
    let marker = directory.join(GIT_MARKER);
    match entry(&marker)? {
        Some(metadata) if metadata.is_dir() => has_head(&marker),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

pub(crate) fn probe_markers(
    root: &AbsolutePathBuf,
    markers: &[&Path],
) -> Result<Vec<AbsolutePathBuf>, WorkspaceError> {
    let mut found = Vec::new();
    for &marker in markers {
        if marker.as_os_str().is_empty()
            || !marker.components().all(|component| match component {
                Component::Normal(_) => true,
                Component::Prefix(_)
                | Component::RootDir
                | Component::CurDir
                | Component::ParentDir => false,
            })
        {
            return Err(WorkspaceError::InvalidRiskMarker(marker.to_path_buf()));
        }
        let path = root.join(marker);
        if entry(&path)?.is_some() {
            found.push(path);
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

pub(crate) fn main_repository(
    checkout: &AbsolutePathBuf,
) -> Result<Option<AbsolutePathBuf>, WorkspaceError> {
    let Some(git_dir) = git_directory(&checkout.as_path().join(GIT_MARKER))? else {
        return Ok(None);
    };
    let Some(git_dir) = canonical_existing(&git_dir)? else {
        return Ok(None);
    };
    if !has_head(&git_dir)? {
        return Ok(None);
    }
    match linked_main(checkout, &git_dir)? {
        Some(main) => Ok(Some(main)),
        None => Ok(Some(checkout.clone())),
    }
}

fn linked_main(
    checkout: &AbsolutePathBuf,
    git_dir: &AbsolutePathBuf,
) -> Result<Option<AbsolutePathBuf>, WorkspaceError> {
    let Some(worktrees) = git_dir.as_path().parent() else {
        return Ok(None);
    };
    if worktrees.file_name() != Some(OsStr::new("worktrees")) {
        return Ok(None);
    }
    let Some(common) = read_pointer(&git_dir.as_path().join("commondir"), b"")? else {
        return Ok(None);
    };
    let Some(common) = canonical_existing(&common)? else {
        return Ok(None);
    };
    if worktrees.parent() != Some(common.as_path()) {
        return Ok(None);
    }
    // Git 的反向指针必须指回当前 checkout 的 .git，而不是另一个目录的同名文件。
    let Some(backlink) = read_pointer(&git_dir.as_path().join("gitdir"), b"")? else {
        return Ok(None);
    };
    let Some(backlink_parent) = backlink.parent() else {
        return Ok(None);
    };
    if backlink.file_name() != Some(OsStr::new(GIT_MARKER))
        || canonical_existing(backlink_parent)?.as_ref() != Some(checkout)
    {
        return Ok(None);
    }
    let Some(main) = common.as_path().parent() else {
        return Ok(None);
    };
    let Some(main_git_dir) = git_directory(&main.join(GIT_MARKER))? else {
        return Ok(None);
    };
    if canonical_existing(&main_git_dir)?.as_ref() != Some(&common) || !has_head(&common)? {
        return Ok(None);
    }
    Ok(Some(absolute(main)?))
}

fn has_head(git_dir: &Path) -> Result<bool, WorkspaceError> {
    Ok(entry(&git_dir.join("HEAD"))?.is_some_and(|metadata| metadata.is_file()))
}

fn git_directory(marker: &Path) -> Result<Option<PathBuf>, WorkspaceError> {
    match entry(marker)? {
        Some(metadata) if metadata.is_dir() => Ok(Some(marker.to_path_buf())),
        Some(metadata) if metadata.is_file() => read_pointer(marker, b"gitdir:"),
        Some(_) | None => Ok(None),
    }
}

fn canonical_existing(path: &Path) -> Result<Option<AbsolutePathBuf>, WorkspaceError> {
    match fs::canonicalize(path) {
        Ok(path) => absolute(&path).map(Some),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(io_error(path, error)),
    }
}

fn read_pointer(file: &Path, prefix: &[u8]) -> Result<Option<PathBuf>, WorkspaceError> {
    let Some(metadata) = entry(file)? else {
        return Ok(None);
    };
    if !metadata.is_file() || metadata.len() > MAX_GIT_POINTER_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    File::open(file)
        .and_then(|file| file.take(MAX_GIT_POINTER_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| io_error(file, error))?;
    if bytes.len() as u64 > MAX_GIT_POINTER_BYTES {
        return Ok(None);
    }
    let Some(target) = bytes
        .trim_ascii()
        .strip_prefix(prefix)
        .map(<[u8]>::trim_ascii)
    else {
        return Ok(None);
    };
    if target.is_empty() {
        return Ok(None);
    }
    #[cfg(unix)]
    let target = {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(target)
    };
    #[cfg(not(unix))]
    let target = OsStr::new(
        str::from_utf8(target)
            .map_err(|error| io_error(file, io::Error::new(io::ErrorKind::InvalidData, error)))?,
    );
    Ok(Some(file.with_file_name(target)))
}
