use dirs::home_dir;
use schemars::JsonSchema;
use serde::de::Error as SerdeError;
use serde::{Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::cell::RefCell;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::ops::Deref;
use std::path::{Component, Display, Path, PathBuf};
use ts_rs::TS;

mod absolutize;
pub mod link;
mod system_aliases;

/// A path that is guaranteed to be absolute and normalized (though it is not
/// guaranteed to be canonicalized or exist on the filesystem).
///
/// IMPORTANT: When deserializing an `AbsolutePathBuf`, a base path must be set
/// using [AbsolutePathBufGuard::new]. If no base path is set, the
/// deserialization will fail unless the path being deserialized is already
/// absolute.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema, TS)]
pub struct AbsolutePathBuf(PathBuf);

impl AbsolutePathBuf {
    fn maybe_expand_home_directory(path: &Path) -> PathBuf {
        if let Some(path_str) = path.to_str()
            && let Some(rest) = path_str.strip_prefix('~')
            && let Some(home) = AbsolutePathBufGuard::home_directory()
        {
            if rest.is_empty() {
                return home;
            } else if let Some(rest) = rest.strip_prefix('/') {
                return home.join(rest.trim_start_matches('/'));
            } else if cfg!(windows)
                && let Some(rest) = rest.strip_prefix('\\')
            {
                return home.join(rest.trim_start_matches('\\'));
            }
        }
        path.to_path_buf()
    }

    pub fn resolve_path_against_base<P: AsRef<Path>, B: AsRef<Path>>(
        path: P,
        base_path: B,
    ) -> Self {
        let expanded = Self::maybe_expand_home_directory(path.as_ref());
        let expanded = normalize_path_for_platform(&expanded);
        let base_path = normalize_path_for_platform(base_path.as_ref());
        Self(absolutize::absolutize_from(
            expanded.as_ref(),
            base_path.as_ref(),
        ))
    }

    pub fn from_absolute_path<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let expanded = Self::maybe_expand_home_directory(path.as_ref());
        let expanded = normalize_path_for_platform(&expanded);
        Ok(Self(absolutize::absolutize(expanded.as_ref())?))
    }

    pub fn from_absolute_path_checked<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let expanded = Self::maybe_expand_home_directory(path.as_ref());
        let expanded = normalize_path_for_platform(&expanded);
        if !expanded.is_absolute() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("path is not absolute: {}", path.as_ref().display()),
            ));
        }

        Ok(Self(absolutize::absolutize_from(
            expanded.as_ref(),
            Path::new("/"),
        )))
    }

    pub fn current_dir() -> io::Result<Self> {
        Self::from_absolute_path(env::current_dir()?)
    }

    /// Construct an absolute path from `path`, resolving relative paths against
    /// the process current working directory.
    pub fn relative_to_current_dir<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        if path.as_ref().is_absolute() {
            return Self::from_absolute_path(path);
        }

        Ok(Self::resolve_path_against_base(path, env::current_dir()?))
    }

    pub fn join<P: AsRef<Path>>(&self, path: P) -> Self {
        Self::resolve_path_against_base(path, &self.0)
    }

    pub fn canonicalize(&self) -> io::Result<Self> {
        dunce::canonicalize(&self.0).map(Self)
    }

    pub fn parent(&self) -> Option<Self> {
        self.0.parent().map(|p| {
            debug_assert!(
                p.is_absolute(),
                "parent of AbsolutePathBuf must be absolute"
            );
            Self(p.to_path_buf())
        })
    }

    pub fn ancestors(&self) -> impl Iterator<Item = Self> + '_ {
        self.0.ancestors().map(|p| {
            debug_assert!(
                p.is_absolute(),
                "ancestor of AbsolutePathBuf must be absolute"
            );
            Self(p.to_path_buf())
        })
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }

    pub fn to_path_buf(&self) -> PathBuf {
        self.0.clone()
    }

    pub fn to_string_lossy(&self) -> Cow<'_, str> {
        self.0.to_string_lossy()
    }

    pub fn display(&self) -> Display<'_> {
        self.0.display()
    }

    /// Returns whether this path is lexically equal to or inside `root`.
    #[must_use]
    pub fn is_within(&self, root: &Path) -> bool {
        is_path_within_root(&self.0, root)
    }
}

fn normalize_path_for_platform(path: &Path) -> Cow<'_, Path> {
    if cfg!(windows)
        && let Some(path) = path.to_str()
        && let Some(normalized) = normalize_windows_device_path(path)
    {
        return Cow::Owned(PathBuf::from(normalized));
    }

    Cow::Borrowed(path)
}

/// Normalizes Windows drive and UNC namespace aliases on any host.
pub fn normalize_windows_device_path(path: &str) -> Option<String> {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        return Some(format!(r"\\{unc}"));
    }
    if let Some(unc) = path.strip_prefix(r"\\.\UNC\") {
        return Some(format!(r"\\{unc}"));
    }
    if let Some(path) = path.strip_prefix(r"\\?\")
        && is_windows_drive_absolute_path(path)
    {
        return Some(path.to_owned());
    }
    if let Some(path) = path.strip_prefix(r"\\.\")
        && is_windows_drive_absolute_path(path)
    {
        return Some(path.to_owned());
    }
    None
}

pub(crate) fn is_windows_drive_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Lexically normalizes `path` without accessing the filesystem.
///
/// Strips supported Windows device/verbatim prefixes (`\\?\`, `\\.\`), collapses
/// `.` segments, resolves `..` against preceding normal components, clamps `..`
/// at filesystem roots, and preserves leading `..` segments on relative paths.
#[must_use]
pub fn lexical_normalize_path(path: &Path) -> PathBuf {
    let normalized_input = normalize_path_for_platform(path);
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in normalized_input.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir) => {
                    stack.push(Component::ParentDir);
                }
                Some(Component::CurDir) => {}
            },
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                stack.push(component);
            }
        }
    }

    if stack.is_empty() {
        if path.as_os_str().is_empty() {
            return PathBuf::new();
        }
        return PathBuf::from(".");
    }

    let mut out = PathBuf::new();
    for component in stack {
        out.push(component.as_os_str());
    }
    out
}

/// Returns whether `path` is lexically equal to or contained within `root`.
///
/// Both paths are normalized with [`lexical_normalize_path`] before comparing
/// whole path components. On Windows, UTF-8 components are compared ASCII
/// case-insensitively.
#[must_use]
pub fn is_path_within_root(path: &Path, root: &Path) -> bool {
    let norm_path = lexical_normalize_path(path);
    let norm_root = lexical_normalize_path(root);
    let mut path_components = norm_path.components();
    let mut saw_root_component = false;

    for root_component in norm_root.components() {
        saw_root_component = true;
        let Some(path_component) = path_components.next() else {
            return false;
        };
        if !components_equal(path_component, root_component) {
            return false;
        }
    }

    saw_root_component
}

pub(crate) fn paths_lexically_equal(lhs: &Path, rhs: &Path) -> bool {
    let norm_lhs = lexical_normalize_path(lhs);
    let norm_rhs = lexical_normalize_path(rhs);
    let mut lhs_iter = norm_lhs.components();
    let mut rhs_iter = norm_rhs.components();
    loop {
        match (lhs_iter.next(), rhs_iter.next()) {
            (Some(a), Some(b)) => {
                if !components_equal(a, b) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(windows)]
fn components_equal(lhs: Component<'_>, rhs: Component<'_>) -> bool {
    if lhs == rhs {
        return true;
    }
    match (lhs.as_os_str().to_str(), rhs.as_os_str().to_str()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

#[cfg(not(windows))]
fn components_equal(lhs: Component<'_>, rhs: Component<'_>) -> bool {
    lhs == rhs
}

/// Extracts the file basename from `path` as UTF-8, falling back to lossy full
/// path display when no filename component is present (e.g. filesystem roots).
#[must_use]
pub fn path_filename(path: &Path) -> String {
    match path.file_name().and_then(OsStr::to_str) {
        Some(name) => name.to_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

/// Canonicalize a path when possible, but preserve the logical absolute path
/// whenever canonicalization would rewrite it through a nested symlink.
///
/// Top-level system aliases such as macOS `/var -> /private/var` still remain
/// canonicalized so existing runtime expectations around those paths stay
/// stable. If the full path cannot be canonicalized, this returns the logical
/// absolute path; use [`canonicalize_existing_preserving_symlinks`] for paths
/// that must exist.
pub fn canonicalize_preserving_symlinks(path: &Path) -> io::Result<PathBuf> {
    let logical = AbsolutePathBuf::from_absolute_path(path)?.into_path_buf();
    let preserve_logical_path = should_preserve_logical_path(&logical);
    match dunce::canonicalize(path) {
        Ok(canonical) if preserve_logical_path && canonical != logical => Ok(logical),
        Ok(canonical) => Ok(canonical),
        Err(_) => Ok(logical),
    }
}

/// Canonicalize an existing path while preserving the logical absolute path
/// whenever canonicalization would rewrite it through a nested symlink.
///
/// Unlike [`canonicalize_preserving_symlinks`], canonicalization failures are
/// propagated so callers can reject invalid working directories early.
pub fn canonicalize_existing_preserving_symlinks(path: &Path) -> io::Result<PathBuf> {
    let logical = AbsolutePathBuf::from_absolute_path(path)?.into_path_buf();
    let canonical = dunce::canonicalize(path)?;
    if should_preserve_logical_path(&logical) && canonical != logical {
        Ok(logical)
    } else {
        Ok(canonical)
    }
}

fn should_preserve_logical_path(logical: &Path) -> bool {
    logical.ancestors().any(|ancestor| {
        let Ok(metadata) = fs::symlink_metadata(ancestor) else {
            return false;
        };
        metadata.file_type().is_symlink() && ancestor.parent().and_then(Path::parent).is_some()
    })
}

impl AsRef<Path> for AbsolutePathBuf {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Deref for AbsolutePathBuf {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<AbsolutePathBuf> for PathBuf {
    fn from(path: AbsolutePathBuf) -> Self {
        path.into_path_buf()
    }
}

/// Helpers for constructing absolute paths in tests.
pub mod test_support {
    use super::AbsolutePathBuf;
    use std::path::{Path, PathBuf};

    /// Creates a platform-absolute [`PathBuf`] from a Unix-style absolute test path.
    ///
    /// On Windows, `/tmp/example` maps to `C:\tmp\example`.
    pub fn test_path_buf(unix_path: &str) -> PathBuf {
        if cfg!(windows) {
            let mut path = PathBuf::from(r"C:\");
            path.extend(
                unix_path
                    .trim_start_matches('/')
                    .split('/')
                    .filter(|segment| !segment.is_empty()),
            );
            path
        } else {
            PathBuf::from(unix_path)
        }
    }

    /// Extension methods for converting paths into [`AbsolutePathBuf`] values in tests.
    pub trait PathExt {
        /// Converts an already absolute path into an [`AbsolutePathBuf`].
        fn abs(&self) -> AbsolutePathBuf;
    }

    impl PathExt for Path {
        #[expect(clippy::expect_used)]
        fn abs(&self) -> AbsolutePathBuf {
            AbsolutePathBuf::from_absolute_path_checked(self)
                .expect("path should already be absolute")
        }
    }

    /// Extension methods for converting path buffers into [`AbsolutePathBuf`] values in tests.
    pub trait PathBufExt {
        /// Converts an already absolute path buffer into an [`AbsolutePathBuf`].
        fn abs(&self) -> AbsolutePathBuf;
    }

    impl PathBufExt for PathBuf {
        fn abs(&self) -> AbsolutePathBuf {
            self.as_path().abs()
        }
    }
}

impl TryFrom<&Path> for AbsolutePathBuf {
    type Error = io::Error;

    fn try_from(value: &Path) -> Result<Self, Self::Error> {
        Self::from_absolute_path(value)
    }
}

impl TryFrom<PathBuf> for AbsolutePathBuf {
    type Error = io::Error;

    fn try_from(value: PathBuf) -> Result<Self, Self::Error> {
        Self::from_absolute_path(value)
    }
}

impl TryFrom<&str> for AbsolutePathBuf {
    type Error = io::Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_absolute_path(value)
    }
}

impl TryFrom<String> for AbsolutePathBuf {
    type Error = io::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::from_absolute_path(value)
    }
}

thread_local! {
    static ABSOLUTE_PATH_BASE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static ABSOLUTE_PATH_HOME: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Ensure this guard is held while deserializing `AbsolutePathBuf` values to
/// provide a base path for resolving relative paths. Because this relies on
/// thread-local storage, the deserialization must be single-threaded and
/// occur on the same thread that created the guard.
pub struct AbsolutePathBufGuard;

impl AbsolutePathBufGuard {
    /// Reads the native deserialization base and validates the guard requirement
    /// before home expansion or namespace normalization. Does not look up cwd.
    pub fn deserialization_base(path: &Path) -> Result<Option<PathBuf>, &'static str> {
        let base = ABSOLUTE_PATH_BASE.with(|cell| cell.borrow().clone());
        if base.is_none() && !path.is_absolute() {
            return Err("AbsolutePathBuf deserialized without a base path");
        }
        Ok(base)
    }

    /// Reads the effective native home, including the thread-local override.
    pub fn home_directory() -> Option<PathBuf> {
        ABSOLUTE_PATH_HOME
            .with(|cell| cell.borrow().clone())
            .or_else(home_dir)
    }

    pub fn new(base_path: &Path) -> Self {
        ABSOLUTE_PATH_BASE.with(|cell| {
            *cell.borrow_mut() = Some(base_path.to_path_buf());
        });
        Self
    }

    /// Resolves home-relative paths against `home_directory` during `operation`.
    /// The operation must complete synchronously on the current thread.
    pub fn with_home_directory<T>(home_directory: &Path, operation: impl FnOnce() -> T) -> T {
        let previous_home =
            ABSOLUTE_PATH_HOME.with(|cell| cell.replace(Some(home_directory.to_path_buf())));
        let _guard = HomeDirectoryGuard(previous_home);
        operation()
    }
}

impl Drop for AbsolutePathBufGuard {
    fn drop(&mut self) {
        ABSOLUTE_PATH_BASE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

struct HomeDirectoryGuard(Option<PathBuf>);

impl Drop for HomeDirectoryGuard {
    fn drop(&mut self) {
        ABSOLUTE_PATH_HOME.with(|cell| {
            *cell.borrow_mut() = self.0.take();
        });
    }
}

impl<'de> Deserialize<'de> for AbsolutePathBuf {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let path = PathBuf::deserialize(deserializer)?;
        match AbsolutePathBufGuard::deserialization_base(&path)
            .map_err(SerdeError::custom)?
            .as_deref()
        {
            Some(base) => Ok(Self::resolve_path_against_base(path, base)),
            None => Self::from_absolute_path(path).map_err(SerdeError::custom),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_path_buf;
    use pretty_assertions::assert_eq;
    #[cfg(unix)]
    use std::os::unix::fs as unix_fs;
    #[cfg(unix)]
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn create_with_absolute_path_ignores_base_path() {
        let base_dir = tempdir().expect("base dir");
        let absolute_dir = tempdir().expect("absolute dir");
        let base_path = base_dir.path();
        let absolute_path = absolute_dir.path().join("file.txt");
        let abs_path_buf =
            AbsolutePathBuf::resolve_path_against_base(&absolute_path, base_path);
        assert_eq!(abs_path_buf.as_path(), absolute_path.as_path());
    }

    #[cfg(unix)]
    #[test]
    fn absolute_paths_do_not_read_current_dir() {
        let status = Command::new(env::current_exe().expect("current test binary"))
            .arg("absolute_paths_with_removed_current_dir_child")
            .arg("--ignored")
            .env("AELITA_ABSOLUTE_PATH_REMOVED_CWD_CHILD", "1")
            .status()
            .expect("run child test");

        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn absolute_paths_with_removed_current_dir_child() {
        if env::var_os("AELITA_ABSOLUTE_PATH_REMOVED_CWD_CHILD").is_none() {
            return;
        }

        let original_cwd = env::current_dir().expect("original cwd");
        let temp_dir = tempdir().expect("temp dir");
        let removed_cwd = temp_dir.path().to_path_buf();
        env::set_current_dir(&removed_cwd).expect("enter temp dir");
        fs::remove_dir(&removed_cwd).expect("remove current dir");
        env::current_dir().expect_err("current dir should be unavailable");

        let path = AbsolutePathBuf::from_absolute_path(test_path_buf(
            "/tmp/app/../app-home/plugins/cache",
        ))
        .expect("absolute path should not require current dir");
        let relative_to_current_dir_path = AbsolutePathBuf::relative_to_current_dir(test_path_buf(
            "/tmp/app/../app-home/plugins/cache",
        ))
        .expect("absolute path should not require current dir");

        env::set_current_dir(original_cwd).expect("restore cwd");
        assert_eq!(
            path.as_path(),
            test_path_buf("/tmp/app-home/plugins/cache")
        );
        assert_eq!(relative_to_current_dir_path, path);
    }

    #[test]
    fn from_absolute_path_checked_rejects_relative_path() {
        for path in [
            "",
            "relative/path",
            r"C:requirements.toml",
            r"\requirements.toml",
        ] {
            let err = AbsolutePathBuf::from_absolute_path_checked(path)
                .expect_err("relative path should fail");

            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn normalize_windows_device_path_strips_supported_verbatim_prefixes() {
        assert_eq!(
            normalize_windows_device_path(r"\\?\D:\c\x\worktrees\2508\swift-base"),
            Some(r"D:\c\x\worktrees\2508\swift-base".to_owned())
        );
        assert_eq!(
            normalize_windows_device_path(r"\\.\D:\c\x\worktrees\2508\swift-base"),
            Some(r"D:\c\x\worktrees\2508\swift-base".to_owned())
        );
        assert_eq!(
            normalize_windows_device_path(r"\\?\UNC\server\share\workspace"),
            Some(r"\\server\share\workspace".to_owned())
        );
        assert_eq!(
            normalize_windows_device_path(r"\\.\UNC\server\share\workspace"),
            Some(r"\\server\share\workspace".to_owned())
        );
        assert_eq!(
            normalize_windows_device_path(r"\\?\GLOBALROOT\Device"),
            None
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn from_absolute_path_strips_windows_verbatim_prefix() {
        let path =
            AbsolutePathBuf::from_absolute_path_checked(r"\\?\D:\c\x\worktrees\2508\swift-base")
                .expect("verbatim drive path should be absolute");

        assert_eq!(
            path.as_path(),
            Path::new(r"D:\c\x\worktrees\2508\swift-base")
        );
    }

    #[test]
    fn relative_path_is_resolved_against_base_path() {
        let temp_dir = tempdir().expect("base dir");
        let base_dir = temp_dir.path();
        let abs_path_buf = AbsolutePathBuf::resolve_path_against_base("file.txt", base_dir);
        assert_eq!(abs_path_buf.as_path(), base_dir.join("file.txt").as_path());
    }

    #[test]
    fn relative_path_dots_are_normalized_against_base_path() {
        let temp_dir = tempdir().expect("base dir");
        let base_dir = temp_dir.path();
        let abs_path_buf =
            AbsolutePathBuf::resolve_path_against_base("./nested/../file.txt", base_dir);
        assert_eq!(abs_path_buf.as_path(), base_dir.join("file.txt").as_path());
    }

    #[test]
    fn canonicalize_returns_absolute_path_buf() {
        let temp_dir = tempdir().expect("base dir");
        fs::create_dir(temp_dir.path().join("one")).expect("create one dir");
        fs::create_dir(temp_dir.path().join("two")).expect("create two dir");
        fs::write(temp_dir.path().join("two").join("file.txt"), "").expect("write file");
        let abs_path_buf =
            AbsolutePathBuf::from_absolute_path(temp_dir.path().join("one/../two/./file.txt"))
                .expect("absolute path");
        assert_eq!(
            abs_path_buf
                .canonicalize()
                .expect("path should canonicalize")
                .as_path(),
            dunce::canonicalize(temp_dir.path().join("two").join("file.txt"))
                .expect("expected path should canonicalize")
                .as_path()
        );
    }

    #[test]
    fn canonicalize_returns_error_for_missing_path() {
        let temp_dir = tempdir().expect("base dir");
        let abs_path_buf = AbsolutePathBuf::from_absolute_path(temp_dir.path().join("missing.txt"))
            .expect("absolute path");

        assert!(abs_path_buf.canonicalize().is_err());
    }

    #[test]
    fn ancestors_returns_absolute_path_bufs() {
        let abs_path_buf =
            AbsolutePathBuf::from_absolute_path_checked(test_path_buf("/tmp/one/two"))
                .expect("absolute path");

        let ancestors = abs_path_buf
            .ancestors()
            .map(AbsolutePathBuf::into_path_buf)
            .collect::<Vec<_>>();

        let expected = vec![
            test_path_buf("/tmp/one/two"),
            test_path_buf("/tmp/one"),
            test_path_buf("/tmp"),
            test_path_buf("/"),
        ];

        assert_eq!(ancestors, expected);
    }

    #[test]
    fn relative_to_current_dir_resolves_relative_path() -> io::Result<()> {
        let current_dir = env::current_dir()?;
        let abs_path_buf = AbsolutePathBuf::relative_to_current_dir("file.txt")?;
        assert_eq!(
            abs_path_buf.as_path(),
            current_dir.join("file.txt").as_path()
        );
        Ok(())
    }

    #[test]
    fn guard_used_in_deserialization() {
        let temp_dir = tempdir().expect("base dir");
        let base_dir = temp_dir.path();
        let relative_path = "subdir/file.txt";
        let abs_path_buf = {
            let _guard = AbsolutePathBufGuard::new(base_dir);
            serde_json::from_str::<AbsolutePathBuf>(&format!(r#""{relative_path}""#))
                .expect("failed to deserialize")
        };
        assert_eq!(
            abs_path_buf.as_path(),
            base_dir.join(relative_path).as_path()
        );
    }

    #[test]
    fn home_directory_root_is_expanded_in_deserialization() {
        let Some(home) = home_dir() else {
            return;
        };
        let temp_dir = tempdir().expect("base dir");
        let abs_path_buf = {
            let _guard = AbsolutePathBufGuard::new(temp_dir.path());
            serde_json::from_str::<AbsolutePathBuf>("\"~\"").expect("failed to deserialize")
        };
        assert_eq!(abs_path_buf.as_path(), home.as_path());
    }

    #[test]
    fn home_directory_subpath_is_expanded_in_deserialization() {
        let Some(home) = home_dir() else {
            return;
        };
        let temp_dir = tempdir().expect("base dir");
        let abs_path_buf = {
            let _guard = AbsolutePathBufGuard::new(temp_dir.path());
            serde_json::from_str::<AbsolutePathBuf>("\"~/code\"").expect("failed to deserialize")
        };
        assert_eq!(abs_path_buf.as_path(), home.join("code").as_path());
    }

    #[test]
    fn explicit_home_directory_is_used_with_existing_path_guards() {
        let home_dir = tempdir().expect("explicit home directory");
        let base_dir = tempdir().expect("base directory");

        let (home_path, relative_path) =
            AbsolutePathBufGuard::with_home_directory(home_dir.path(), || {
                let _guard = AbsolutePathBufGuard::new(base_dir.path());
                let home_path = serde_json::from_str::<AbsolutePathBuf>("\"~/code\"")
                    .expect("deserialize home-relative path");
                let relative_path = serde_json::from_str::<AbsolutePathBuf>("\"project/file\"")
                    .expect("deserialize relative path");
                (home_path, relative_path)
            });

        assert_eq!(home_path.as_path(), home_dir.path().join("code"));
        assert_eq!(
            relative_path.as_path(),
            base_dir.path().join("project/file")
        );
        assert!(serde_json::from_str::<AbsolutePathBuf>("\"project/file\"").is_err());
    }

    #[test]
    fn nested_explicit_home_directories_restore_the_previous_home() {
        let outer_home = tempdir().expect("outer home directory");
        let inner_home = tempdir().expect("inner home directory");

        let (inner_path, restored_path) =
            AbsolutePathBufGuard::with_home_directory(outer_home.path(), || {
                let inner_path =
                    AbsolutePathBufGuard::with_home_directory(inner_home.path(), || {
                        AbsolutePathBuf::from_absolute_path("~/project")
                            .expect("resolve path with inner home")
                    });
                let restored_path = AbsolutePathBuf::from_absolute_path("~/project")
                    .expect("resolve path with restored home");
                (inner_path, restored_path)
            });

        assert_eq!(inner_path.as_path(), inner_home.path().join("project"));
        assert_eq!(restored_path.as_path(), outer_home.path().join("project"));
    }

    #[test]
    fn home_directory_double_slash_is_expanded_in_deserialization() {
        let Some(home) = home_dir() else {
            return;
        };
        let temp_dir = tempdir().expect("base dir");
        let abs_path_buf = {
            let _guard = AbsolutePathBufGuard::new(temp_dir.path());
            serde_json::from_str::<AbsolutePathBuf>("\"~//code\"").expect("failed to deserialize")
        };
        assert_eq!(abs_path_buf.as_path(), home.join("code").as_path());
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_preserving_symlinks_keeps_logical_symlink_path() {
        let temp_dir = tempdir().expect("temp dir");
        let real = temp_dir.path().join("real");
        let link = temp_dir.path().join("link");
        fs::create_dir_all(&real).expect("create real dir");
        unix_fs::symlink(&real, &link).expect("create symlink");

        let canonicalized =
            canonicalize_preserving_symlinks(&link).expect("canonicalize preserving symlinks");

        assert_eq!(canonicalized, link);
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_preserving_symlinks_keeps_logical_missing_child_under_symlink() {
        let temp_dir = tempdir().expect("temp dir");
        let real = temp_dir.path().join("real");
        let link = temp_dir.path().join("link");
        fs::create_dir_all(&real).expect("create real dir");
        unix_fs::symlink(&real, &link).expect("create symlink");
        let missing = link.join("missing.txt");

        let canonicalized =
            canonicalize_preserving_symlinks(&missing).expect("canonicalize preserving symlinks");

        assert_eq!(canonicalized, missing);
    }

    #[test]
    fn canonicalize_existing_preserving_symlinks_errors_for_missing_path() {
        let temp_dir = tempdir().expect("temp dir");
        let missing = temp_dir.path().join("missing");

        let err = canonicalize_existing_preserving_symlinks(&missing)
            .expect_err("missing path should fail canonicalization");

        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_existing_preserving_symlinks_keeps_logical_symlink_path() {
        let temp_dir = tempdir().expect("temp dir");
        let real = temp_dir.path().join("real");
        let link = temp_dir.path().join("link");
        fs::create_dir_all(&real).expect("create real dir");
        unix_fs::symlink(&real, &link).expect("create symlink");

        let canonicalized =
            canonicalize_existing_preserving_symlinks(&link).expect("canonicalize symlink");

        assert_eq!(canonicalized, link);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn home_directory_backslash_subpath_is_expanded_in_deserialization() {
        let Some(home) = home_dir() else {
            return;
        };
        let temp_dir = tempdir().expect("base dir");
        let abs_path_buf = {
            let _guard = AbsolutePathBufGuard::new(temp_dir.path());
            let input =
                serde_json::to_string(r#"~\code"#).expect("string should serialize as JSON");
            serde_json::from_str::<AbsolutePathBuf>(&input).expect("is valid abs path")
        };
        assert_eq!(abs_path_buf.as_path(), home.join("code").as_path());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn canonicalize_preserving_symlinks_avoids_verbatim_prefixes() {
        let temp_dir = tempdir().expect("temp dir");

        let canonicalized =
            canonicalize_preserving_symlinks(temp_dir.path()).expect("canonicalize");

        assert_eq!(
            canonicalized,
            dunce::canonicalize(temp_dir.path()).expect("canonicalize temp dir")
        );
        assert!(
            !canonicalized.to_string_lossy().starts_with(r"\\?\"),
            "expected a non-verbatim Windows path, got {canonicalized:?}"
        );
    }

    #[test]
    fn lexical_normalize_path_collapses_dots_and_preserves_leading_parent_dirs() {
        assert_eq!(lexical_normalize_path(Path::new("")), PathBuf::new());
        assert_eq!(lexical_normalize_path(Path::new(".")), PathBuf::from("."));
        assert_eq!(
            lexical_normalize_path(Path::new("a/..")),
            PathBuf::from(".")
        );
        assert_eq!(
            lexical_normalize_path(Path::new("a/b/../c/./d")),
            PathBuf::from("a").join("c").join("d")
        );
        assert_eq!(
            lexical_normalize_path(Path::new("../a/b/..")),
            PathBuf::from("..").join("a")
        );
        assert_eq!(
            lexical_normalize_path(Path::new("/a/b/../../../etc")),
            PathBuf::from("/etc")
        );
    }

    #[cfg(windows)]
    #[test]
    fn lexical_normalize_path_strips_windows_verbatim_prefix() {
        assert_eq!(
            lexical_normalize_path(Path::new(r"\\?\C:\work\.\sub\..\file.txt")),
            PathBuf::from(r"C:\work\file.txt")
        );
    }

    #[test]
    fn is_path_within_root_respects_component_boundaries_and_parent_traversal() {
        let root = test_path_buf("/work/repo");
        assert!(is_path_within_root(&root, &root));
        assert!(is_path_within_root(&root.join("src/lib.rs"), &root));
        assert!(is_path_within_root(
            &root.join("src/../Cargo.toml"),
            &root
        ));
        assert!(!is_path_within_root(&root.join("../repo_other"), &root));
        assert!(!is_path_within_root(
            &test_path_buf("/work/repo_extra/file.rs"),
            &root
        ));
        assert!(!is_path_within_root(&root, Path::new("")));
    }

    #[cfg(windows)]
    #[test]
    fn is_path_within_root_is_case_insensitive_on_windows() {
        assert!(is_path_within_root(
            Path::new(r"c:\Work\Repo\src\lib.rs"),
            Path::new(r"C:\work\repo")
        ));
        assert!(!is_path_within_root(
            Path::new(r"D:\work\repo\src\lib.rs"),
            Path::new(r"C:\work\repo")
        ));
    }

    #[test]
    fn path_filename_returns_basename_or_root_fallback() {
        assert_eq!(path_filename(Path::new("/a/b/archive.tar.gz")), "archive.tar.gz");
        assert_eq!(path_filename(Path::new("file.txt")), "file.txt");
        assert_eq!(path_filename(Path::new("/")), "/");
    }
}
