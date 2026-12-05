//! Typed, immutable `file:` URIs with cross-platform path inspection.
//!
//! See [`PathUri`] for scheme, normalization, and serialization behavior.

use aelita_absolute_path::{AbsolutePathBuf, normalize_windows_device_path};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::Error as SerdeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;
use std::env::consts::OS;
use std::ffi::OsString;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::io::{self, ErrorKind};
use std::iter::{once, successors};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;
use ts_rs::TS;
use url::Url;

mod absolute_path_normalization;
mod api_path_string;
mod archive_path;
mod config_path;
mod native_path_bytes;
mod platform;

use absolute_path_normalization::path_uri_from_segments;

pub use api_path_string::{LegacyAppPathString, LegacyAppPathStringError};
pub use archive_path::{
    ArchiveInnerPathError, ArchiveMemberTarget, archive_member_split_candidates,
    canonicalize_archive_member_name, normalize_archive_inner_path, split_archive_member_syntax,
};
pub use platform::Platform;

pub const FILE_SCHEME: &str = "file";
const BAD_PATH_URI_PREFIX: &str = "file:///%00/bad/path/";

/// An immutable, cross-platform representation of a `file:` URI.
///
/// Only the `file:` scheme is currently accepted. Construction validates the
/// URL, and the URI cannot be mutated after construction. [`Self::basename`],
/// [`Self::parent`], and [`Self::join`] operate on URI path segments without
/// interpreting them using the current host operating system. Fallback URIs
/// created by [`Self::from_abs_path`] are opaque to these lexical operations.
///
/// `file:` paths retain their URI spelling so they can be parsed independently
/// of the current host, except that Windows drive letters are canonicalized to
/// uppercase. A local POSIX `file:` URI can also retain percent-encoded non-UTF-8
/// bytes for lossless native round trips.
///
/// Path operations use `/` URI separators on every host. Lexical path operations
/// preserve a URL authority without interpreting Windows drive or UNC roots from
/// path text. Windows path equality and hashing ignore ASCII case, while POSIX
/// paths remain case-sensitive. Native path normalization, filesystem aliases,
/// symlinks, and Unicode normalization are not resolved.
///
/// Serde represents a `PathUri` as its canonical URI string. Deserialization
/// accepts only valid `file:` URI strings. These strings round-trip through
/// their canonical URL form, including encoded non-UTF-8 path bytes.
#[derive(Clone, Debug, TS)]
#[ts(type = "string")]
pub struct PathUri(Url);

impl PartialEq for PathUri {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        let (Some(path), Some(other_path)) = (
            self.windows_identity_path_bytes(),
            other.windows_identity_path_bytes(),
        ) else {
            return false;
        };
        self.0.host_str() == other.0.host_str() && path.eq_ignore_ascii_case(&other_path)
    }
}

impl Eq for PathUri {}

impl Hash for PathUri {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Some(path) = self.windows_identity_path_bytes() else {
            self.0.hash(state);
            return;
        };
        self.0.host_str().hash(state);
        path.len().hash(state);
        for byte in path.as_ref() {
            byte.to_ascii_lowercase().hash(state);
        }
    }
}

impl PathUri {
    /// Parses and validates a `file:` URI.
    pub fn parse(uri: &str) -> Result<Self, PathUriParseError> {
        Url::parse(uri)?.try_into()
    }

    /// Converts an absolute path on the current host to a `file:` URI.
    ///
    /// Paths without a valid URI representation are replaced by
    /// `file:///%00/bad/path/<base64>`, where `<base64>` is the URL-safe, unpadded
    /// encoding of the original path (Unix bytes or Windows UTF-16LE).
    pub fn from_abs_path(path: &AbsolutePathBuf) -> Self {
        if let Ok(url) = Url::from_file_path(path.as_path())
            && let Ok(uri) = Self::try_from(url)
            && uri.0.host_str() != Some("")
            && uri.infer_path_convention() == Some(PathConvention::native())
        {
            return uri;
        }

        #[cfg(unix)]
        let path_bytes = path.as_path().as_os_str().as_bytes().to_vec();
        #[cfg(windows)]
        let path_bytes = path
            .as_path()
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        Self::from_opaque_path_bytes(&path_bytes)
    }

    /// Parses an absolute native path using the specified path convention,
    /// falling back to an opaque URI when its ordinary URI spelling would
    /// imply a different convention.
    pub(crate) fn from_absolute_native_path(
        path: &str,
        convention: PathConvention,
    ) -> Option<Self> {
        let uri = match convention {
            PathConvention::Posix => parse_posix_path(path),
            PathConvention::Windows => parse_windows_path(path),
        }?;
        if uri.0.host_str() != Some("") && uri.infer_path_convention() == Some(convention) {
            return Some(uri);
        }
        Some(match convention {
            PathConvention::Posix => Self::from_opaque_path_bytes(path.as_bytes()),
            PathConvention::Windows => windows_opaque_path_uri(path),
        })
    }

    #[expect(clippy::unreachable)]
    fn from_opaque_path_bytes(path_bytes: &[u8]) -> Self {
        let encoded_path = URL_SAFE_NO_PAD.encode(path_bytes);
        let Ok(uri) = Self::parse(&format!("{BAD_PATH_URI_PREFIX}{encoded_path}")) else {
            unreachable!("URL-safe base64 always produces a valid fallback path URI");
        };
        uri
    }

    /// Converts a path on the current host to a `file:` URI.
    ///
    /// Relative paths are reported as invalid input. Absolute paths without a
    /// valid URI representation use the fallback documented on
    /// [`Self::from_abs_path`].
    pub fn from_host_native_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = AbsolutePathBuf::from_absolute_path_checked(path)
            .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err))?;
        Ok(Self::from_abs_path(&path))
    }

    /// Returns the percent-encoded URI path.
    ///
    /// The URL authority is not included. For example,
    /// `file://server/share/file.rs` has the path `/share/file.rs`.
    pub fn encoded_path(&self) -> &str {
        self.0.path()
    }

    /// Returns the percent-decoded URI path without requiring valid UTF-8.
    ///
    /// The URL authority is not included.
    pub fn decoded_path_bytes(&self) -> Cow<'_, [u8]> {
        urlencoding::decode_binary(self.encoded_path().as_bytes())
    }

    fn windows_identity_path_bytes(&self) -> Option<Cow<'_, [u8]>> {
        if self.infer_path_convention() != Some(PathConvention::Windows)
            || self.opaque_fallback_bytes().is_some()
            || self.0.path_segments()?.any(|segment| {
                urlencoding::decode_binary(segment.as_bytes())
                    .iter()
                    .any(|byte| matches!(byte, b'/' | b'\\'))
            })
        {
            return None;
        }
        Some(urlencoding::decode_binary(self.0.path().as_bytes()))
    }

    fn opaque_fallback_bytes(&self) -> Option<Vec<u8>> {
        decode_bad_path_uri(&self.0)
    }

    /// Infers the native path convention represented by this URI.
    ///
    /// A URI authority is treated as a Windows UNC host, and a leading
    /// drive-letter segment such as `C:` is treated as a Windows drive. All
    /// other ordinary file URIs are treated as POSIX paths.
    pub fn infer_path_convention(&self) -> Option<PathConvention> {
        if let Some(path_bytes) = self.opaque_fallback_bytes() {
            return infer_opaque_path_convention(&path_bytes);
        }
        if self.0.host_str().is_some() {
            return Some(PathConvention::Windows);
        }

        let has_windows_drive = self
            .0
            .path_segments()
            .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
            .is_some_and(is_windows_drive_uri_segment);
        if has_windows_drive {
            Some(PathConvention::Windows)
        } else {
            Some(PathConvention::Posix)
        }
    }

    /// Renders this URI using the native path syntax inferred from its shape.
    pub fn inferred_native_path_string(&self) -> String {
        match self.infer_path_convention() {
            Some(convention) => match LegacyAppPathString::from_path_uri(self, convention) {
                Ok(rendered) => rendered.into_string(),
                Err(_err) => self.to_string(),
            },
            None => self.to_string(),
        }
    }

    /// Returns the decoded final URI path segment, or `None` for the URI root
    /// or an opaque fallback URI created by [`Self::from_abs_path`].
    pub fn basename(&self) -> Option<String> {
        if decode_bad_path_uri(&self.0).is_some() {
            return None;
        }

        self.0
            .path_segments()?
            .rfind(|segment| !segment.is_empty())
            .map(decode_uri_path)
    }

    /// Renders this URI as a path-flavored string using its inferred convention.
    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(self.inferred_native_path_string())
    }

    /// Returns the lexical parent without crossing the inferred native path root.
    ///
    /// POSIX `/`, Windows drive roots, Windows UNC share roots, and opaque fallback
    /// URIs created by [`Self::from_abs_path`] have no parent.
    pub fn parent(&self) -> Option<Self> {
        if decode_bad_path_uri(&self.0).is_some() {
            return None;
        }

        let convention = self.infer_path_convention()?;
        let anchor_depth = usize::from(convention == PathConvention::Windows);
        let depth = self
            .0
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .count();
        if depth <= anchor_depth {
            return None;
        }
        let mut url = self.0.clone();
        {
            let Ok(mut segments) = url.path_segments_mut() else {
                return None;
            };
            segments.pop_if_empty().pop();
        }
        Some(Self(url))
    }

    /// Returns this URI and each lexical parent up to its inferred native path root.
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        successors(Some(self.clone()), Self::parent)
    }

    /// Returns true when this URI is lexically equal to or below `base`.
    pub fn starts_with(&self, base: &Self) -> bool {
        if self == base {
            return true;
        }
        if decode_bad_path_uri(&self.0).is_some() || decode_bad_path_uri(&base.0).is_some() {
            return false;
        }
        if self.0.host_str() != base.0.host_str() {
            return false;
        }

        let convention = self.infer_path_convention();
        if convention != base.infer_path_convention() {
            return false;
        }
        let convention = convention.unwrap_or(PathConvention::Posix);
        let Some(path_segments) = containment_path_segments(&self.0, convention) else {
            return false;
        };
        let Some(base_segments) = containment_path_segments(&base.0, convention) else {
            return false;
        };
        native_path_segments_start_with(&path_segments, &base_segments, convention)
    }

    /// Returns whether the lexical subtrees rooted at these URIs overlap.
    ///
    /// Returns `None` when either URI does not expose unambiguous lexical
    /// components. Equal URIs are known to overlap even when they are opaque.
    pub fn overlaps(&self, other: &Self) -> Option<bool> {
        if self == other {
            return Some(true);
        }
        self.lexical_depth()?;
        other.lexical_depth()?;
        Some(self.starts_with(other) || other.starts_with(self))
    }

    /// Returns true for a fallback URI that losslessly stores native path bytes.
    pub fn is_opaque(&self) -> bool {
        self.opaque_fallback_bytes().is_some()
    }

    /// Returns the number of non-empty path segments when this URI is safe for
    /// lexical containment.
    pub fn lexical_depth(&self) -> Option<usize> {
        if decode_bad_path_uri(&self.0).is_some() {
            return None;
        }
        let convention = self.infer_path_convention()?;
        containment_path_segments(&self.0, convention).map(|segments| segments.len())
    }

    /// Returns the decoded relative path from `base` to this URI.
    pub fn relative_path_from(&self, base: &Self) -> Option<String> {
        if self == base {
            return Some(String::new());
        }
        if decode_bad_path_uri(&self.0).is_some()
            || decode_bad_path_uri(&base.0).is_some()
            || self.0.host_str() != base.0.host_str()
            || self.infer_path_convention() != base.infer_path_convention()
        {
            return None;
        }

        let convention = self.infer_path_convention()?;
        let path_segments = containment_path_segments(&self.0, convention)?;
        let base_segments = containment_path_segments(&base.0, convention)?;
        if !native_path_segments_start_with(&path_segments, &base_segments, convention) {
            return None;
        }
        let relative_segments = &path_segments[base_segments.len()..];
        let separator = match convention {
            PathConvention::Posix => "/",
            PathConvention::Windows => "\\",
        };
        Some(
            relative_segments
                .iter()
                .map(|segment| decode_uri_path(segment))
                .collect::<Vec<_>>()
                .join(separator),
        )
    }

    /// Lexically resolves native absolute or relative path text against this URI.
    pub fn join(&self, path: &str) -> Result<Self, PathUriParseError> {
        if path.contains('\0') {
            return Err(PathUriParseError::InvalidFileUriPath {
                path: path.to_owned(),
            });
        }
        if path.is_empty() {
            return Ok(self.clone());
        }
        let convention =
            self.infer_path_convention()
                .ok_or_else(|| PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                })?;
        if let Some(absolute) = Self::from_absolute_native_path(path, convention) {
            return Ok(absolute);
        }
        let path_bytes = path.as_bytes();
        let path = if convention == PathConvention::Windows
            && matches!(path_bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        {
            let same_drive = self
                .0
                .path_segments()
                .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
                .is_some_and(|segment| {
                    is_windows_drive_uri_segment(segment)
                        && segment.as_bytes()[0].eq_ignore_ascii_case(&path_bytes[0])
                });
            if !same_drive {
                return Err(PathUriParseError::InvalidFileUriPath {
                    path: path.to_owned(),
                });
            }
            path.split_once(':').map_or(path, |(_, tail)| tail)
        } else {
            path
        };
        let path_bytes = path.as_bytes();
        if decode_bad_path_uri(&self.0).is_some() {
            return Err(PathUriParseError::InvalidFileUriPath {
                path: self.to_string(),
            });
        }

        let mut url = self.0.clone();
        let anchor_depth = usize::from(convention == PathConvention::Windows);
        let mut depth = url
            .path_segments()
            .map(|segments| segments.filter(|segment| !segment.is_empty()).count())
            .unwrap_or_default();
        let windows_root_relative = convention == PathConvention::Windows
            && matches!(path_bytes, [b'\\' | b'/', rest @ ..] if !matches!(rest, [b'\\' | b'/', ..]));
        {
            let Ok(mut segments) = url.path_segments_mut() else {
                return Err(PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                });
            };
            segments.pop_if_empty();
            if windows_root_relative {
                while depth > anchor_depth {
                    segments.pop();
                    depth -= 1;
                }
            }
            let normalized_path = match convention {
                PathConvention::Posix => Cow::Borrowed(path),
                PathConvention::Windows => Cow::Owned(path.replace('\\', "/")),
            };
            for component in normalized_path.split('/') {
                match component {
                    "" | "." => {}
                    ".." => {
                        if depth > anchor_depth {
                            segments.pop();
                            depth -= 1;
                        }
                    }
                    component => {
                        segments.push(component);
                        depth += 1;
                    }
                }
            }
        }
        Self::try_from(url)
    }

    /// Lexically resolves a relative native path that remains at or below this URI.
    ///
    /// Absolute, Windows root- or drive-relative, and escaping paths are rejected.
    pub fn join_descendant(&self, path: &str) -> Result<Self, PathUriParseError> {
        let descendant = self.join(path)?;
        let windows = self.infer_path_convention() == Some(PathConvention::Windows);
        if path.starts_with('/')
            || windows
                && (path.starts_with('\\')
                    || PathConvention::Windows
                        .path_segments(path)
                        .any(|segment| segment.contains(':')))
            || !descendant.starts_with(self)
        {
            return Err(PathUriParseError::JoinPathMustBeDescendant(
                path.to_owned(),
            ));
        }
        Ok(descendant)
    }

    /// Converts this file URI to a path using the current host's path rules.
    pub fn to_abs_path(&self) -> io::Result<AbsolutePathBuf> {
        if self.infer_path_convention() != Some(PathConvention::native())
            || (PathConvention::native() == PathConvention::Windows
                && containment_path_segments(&self.0, PathConvention::Windows).is_none())
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            ));
        }
        if let Some(path_bytes) = decode_bad_path_uri(&self.0) {
            #[cfg(unix)]
            let decoded_path = Some(PathBuf::from(OsString::from_vec(path_bytes)));
            #[cfg(windows)]
            let decoded_path = path_bytes.len().is_multiple_of(2).then(|| {
                let (units, _) = path_bytes.as_chunks();
                let path_wide: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
                PathBuf::from(OsString::from_wide(&path_wide))
            });
            if let Some(decoded_path) = decoded_path
                && let Ok(path) = AbsolutePathBuf::from_absolute_path_checked(decoded_path)
                && Self::from_abs_path(&path).eq(self)
            {
                return Ok(path);
            }

            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            ));
        }

        let path = self.0.to_file_path().map_err(|()| {
            io::Error::new(
                ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            )
        })?;
        match AbsolutePathBuf::from_absolute_path_checked(path) {
            Ok(abs) => Ok(abs),
            Err(_err) => Err(io::Error::new(
                ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            )),
        }
    }

    /// Returns a clone of the canonical URL.
    pub fn to_url(&self) -> Url {
        self.0.clone()
    }

    /// Renders this `file:` URI with an optional query string attached (for
    /// example, SQLite `file:///path/to/db.sqlite?immutable=1`).
    ///
    /// Returns `None` for opaque fallback URIs that do not have a standard
    /// `file:` path representation.
    #[must_use]
    pub fn to_file_uri_with_query(&self, query: &str) -> Option<String> {
        if self.opaque_fallback_bytes().is_some() {
            return None;
        }
        let mut url = self.0.clone();
        url.set_query((!query.is_empty()).then_some(query));
        Some(url.into())
    }
}

/// Builds a `file:` URI with a query string for `path` (for example,
/// `build_file_uri_with_query(path, "immutable=1")` for read-only immutable
/// SQLite opens).
///
/// Uses [`PathUri`] when `path` can be resolved to a standard host `file:` URI,
/// normalizing Windows verbatim prefixes (`\\?\`) and UNC paths automatically,
/// and falls back to manual RFC 8089 percent-encoding otherwise.
#[must_use]
pub fn build_file_uri_with_query(path: &Path, query: &str) -> String {
    if let Ok(uri) = PathUri::from_host_native_path(path)
        && let Some(rendered) = uri.to_file_uri_with_query(query)
    {
        return rendered;
    }
    if let Ok(abs) = AbsolutePathBuf::relative_to_current_dir(path)
        && let Some(rendered) = PathUri::from_abs_path(&abs).to_file_uri_with_query(query)
    {
        return rendered;
    }
    encode_fallback_file_uri_with_query(path, query)
}

fn encode_fallback_file_uri_with_query(path: &Path, query: &str) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + query.len() + 8);
    encoded.push_str("file:");
    if !raw.starts_with('/') {
        encoded.push('/');
    }
    for ch in raw.chars() {
        match ch {
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            '%' => encoded.push_str("%25"),
            ' ' => encoded.push_str("%20"),
            other => encoded.push(other),
        }
    }
    if !query.is_empty() {
        encoded.push('?');
        encoded.push_str(query);
    }
    encoded
}

impl TryFrom<Url> for PathUri {
    type Error = PathUriParseError;

    fn try_from(url: Url) -> Result<Self, Self::Error> {
        if url.scheme() != FILE_SCHEME {
            return Err(PathUriParseError::UnsupportedScheme(
                url.scheme().to_owned(),
            ));
        }
        validate_file_url(&url)?;
        let url = without_localhost_authority(url)?;
        let url = with_normalized_windows_drive_letter(url);
        Ok(Self(url))
    }
}

impl TryFrom<String> for PathUri {
    type Error = PathUriParseError;

    fn try_from(uri: String) -> Result<Self, Self::Error> {
        Self::parse(&uri)
    }
}

impl From<AbsolutePathBuf> for PathUri {
    fn from(p: AbsolutePathBuf) -> Self {
        Self::from_abs_path(&p)
    }
}

impl<'de> Deserialize<'de> for PathUri {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(SerdeError::custom)
    }
}

impl FromStr for PathUri {
    type Err = PathUriParseError;

    fn from_str(uri: &str) -> Result<Self, Self::Err> {
        Self::parse(uri)
    }
}

impl fmt::Display for PathUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for PathUri {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.0.as_str())
    }
}

impl JsonSchema for PathUri {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("PathUri")
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        String::json_schema(generator)
    }
}

/// Removes the local `localhost` alias while retaining non-local UNC authority.
fn without_localhost_authority(mut url: Url) -> Result<Url, PathUriParseError> {
    if url.host_str() == Some("localhost") {
        url.set_host(None)?;
    }
    Ok(url)
}

fn with_normalized_windows_drive_letter(mut url: Url) -> Url {
    if url.host_str().is_some() {
        return url;
    }

    let path = url.path();
    let trimmed = path.trim_start_matches('/');
    let Some(drive) = trimmed.split('/').next() else {
        return url;
    };
    if !is_windows_drive_uri_segment(drive) || drive.as_bytes()[0].is_ascii_uppercase() {
        return url;
    }

    let leading_slashes = path.len() - trimmed.len();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return url;
    };
    let rest = chars.as_str();
    let mut normalized_path = String::with_capacity(path.len());
    for _ in 0..leading_slashes {
        normalized_path.push('/');
    }
    normalized_path.push(first.to_ascii_uppercase());
    normalized_path.push_str(rest);
    url.set_path(&normalized_path);
    url
}

/// Percent-decodes a URI path when it is valid UTF-8.
fn decode_uri_path(path: &str) -> String {
    match urlencoding::decode(path) {
        Ok(decoded) => decoded.into_owned(),
        Err(_err) => path.to_owned(),
    }
}

/// Returns the original platform path bytes from a canonical bad-path URI.
fn decode_bad_path_uri(url: &Url) -> Option<Vec<u8>> {
    let encoded_path = url.as_str().strip_prefix(BAD_PATH_URI_PREFIX)?;
    if encoded_path.is_empty() || encoded_path.contains('/') {
        return None;
    }

    let Ok(path_bytes) = URL_SAFE_NO_PAD.decode(encoded_path) else {
        return None;
    };
    (URL_SAFE_NO_PAD.encode(&path_bytes) == encoded_path).then_some(path_bytes)
}

fn is_windows_drive_uri_segment(segment: &str) -> bool {
    matches!(
        segment.as_bytes(),
        [drive, b':'] | [drive, b'%', b'3', b'A' | b'a'] if drive.is_ascii_alphabetic()
    )
}

fn containment_path_segments(url: &Url, convention: PathConvention) -> Option<Vec<&str>> {
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    (!segments.iter().any(|segment| {
        urlencoding::decode_binary(segment.as_bytes())
            .iter()
            .any(|byte| *byte == b'/' || (convention == PathConvention::Windows && *byte == b'\\'))
    }))
    .then_some(segments)
}

fn native_path_segments_start_with(
    path_segments: &[&str],
    base_segments: &[&str],
    convention: PathConvention,
) -> bool {
    match convention {
        PathConvention::Posix => {
            path_segments.len() >= base_segments.len()
                && path_segments.iter().zip(base_segments).all(|(path, base)| {
                    urlencoding::decode_binary(path.as_bytes())
                        == urlencoding::decode_binary(base.as_bytes())
                })
        }
        PathConvention::Windows => {
            path_segments.len() >= base_segments.len()
                && path_segments.iter().zip(base_segments).all(|(path, base)| {
                    path.eq_ignore_ascii_case(base)
                        || decode_uri_path(path).eq_ignore_ascii_case(&decode_uri_path(base))
                })
        }
    }
}

fn infer_opaque_path_convention(path_bytes: &[u8]) -> Option<PathConvention> {
    if path_bytes.starts_with(b"/") && !path_bytes.starts_with(b"/\0") {
        return Some(PathConvention::Posix);
    }
    if !path_bytes.len().is_multiple_of(2) {
        return None;
    }

    let (units, _) = path_bytes.as_chunks();
    let mut path_wide = units.iter().copied().map(u16::from_le_bytes);
    let first = path_wide.next()?;
    let second = path_wide.next()?;
    let has_drive = u8::try_from(first).is_ok_and(|drive| drive.is_ascii_alphabetic())
        && second == u16::from(b':');
    let is_separator = |character| character == u16::from(b'\\') || character == u16::from(b'/');
    let has_unc_prefix = is_separator(first) && is_separator(second);
    (has_drive || has_unc_prefix).then_some(PathConvention::Windows)
}

fn parse_posix_path(path: &str) -> Option<PathUri> {
    let path = path.strip_prefix('/')?;
    if path.contains('\0') {
        return Some(PathUri::from_opaque_path_bytes(
            format!("/{path}").as_bytes(),
        ));
    }
    path_uri_from_segments(PathConvention::Posix, None, path.split('/'))
}

fn parse_windows_path(path: &str) -> Option<PathUri> {
    if let Some(normalized_path) = normalize_windows_device_path(path) {
        if let Some(unc_path) = normalized_path.strip_prefix(r"\\") {
            let mut components = unc_path.split(is_windows_separator_char);
            if matches!(components.next(), None | Some("" | "." | ".."))
                || matches!(components.next(), None | Some("" | "." | ".."))
            {
                return Some(windows_opaque_path_uri(path));
            }
        }
        return Some(
            parse_unnormalized_windows_path(&normalized_path)
                .filter(|uri| {
                    uri.infer_path_convention() == Some(PathConvention::Windows)
                        && uri.opaque_fallback_bytes().is_none()
                        && (!normalized_path.starts_with(r"\\")
                            || uri.0.host_str().is_some_and(|host| !host.is_empty()))
                })
                .unwrap_or_else(|| windows_opaque_path_uri(path)),
        );
    }
    parse_unnormalized_windows_path(path)
}

fn parse_unnormalized_windows_path(path: &str) -> Option<PathUri> {
    let bytes = path.as_bytes();
    let uses_namespace = matches!(
        bytes,
        [first, second, namespace @ (b'.' | b'?'), separator, ..]
            if is_windows_separator_byte(*first)
                && is_windows_separator_byte(*second)
                && is_windows_separator_byte(*separator)
                && matches!(*namespace, b'.' | b'?')
    );
    if uses_namespace || path.contains('\0') {
        return Some(windows_opaque_path_uri(path));
    }

    if matches!(
        bytes,
        [drive, b':', separator, ..]
            if drive.is_ascii_alphabetic() && is_windows_separator_byte(*separator)
    ) {
        let (drive_segment, after_drive) = path.split_at_checked(2)?;
        let rest = after_drive.get(1..)?;
        return path_uri_from_segments(
            PathConvention::Windows,
            None,
            once(drive_segment).chain(rest.split(is_windows_separator_char)),
        );
    }

    if matches!(bytes, [first, second, ..]
        if is_windows_separator_byte(*first) && is_windows_separator_byte(*second))
    {
        let rest = path.get(2..)?;
        let mut components = rest.split(is_windows_separator_char);
        let host = components.next().filter(|host| !host.is_empty())?;
        let share = components.next().filter(|share| !share.is_empty())?;
        if matches!(host, "." | "..") || matches!(share, "." | "..") {
            return Some(windows_opaque_path_uri(path));
        }
        return path_uri_from_segments(
            PathConvention::Windows,
            Some(host),
            once(share).chain(components),
        )
        .filter(|uri| {
            uri.0
                .host_str()
                .is_some_and(|parsed| parsed.eq_ignore_ascii_case(host))
        })
        .or_else(|| Some(windows_opaque_path_uri(path)));
    }

    None
}

fn windows_opaque_path_uri(path: &str) -> PathUri {
    let path_bytes = path
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    PathUri::from_opaque_path_bytes(&path_bytes)
}

fn is_windows_separator_char(character: char) -> bool {
    matches!(character, '\\' | '/')
}

pub(crate) fn is_windows_separator_byte(character: u8) -> bool {
    matches!(character, b'\\' | b'/')
}

/// Rejects URI metadata that has no defined meaning for `file:` URIs.
fn validate_common_known_uri(url: &Url) -> Result<(), PathUriParseError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PathUriParseError::CredentialsNotAllowed);
    }
    if url.port().is_some() {
        return Err(PathUriParseError::PortNotAllowed);
    }
    if url.query().is_some() {
        return Err(PathUriParseError::QueryNotAllowed);
    }
    if url.fragment().is_some() {
        return Err(PathUriParseError::FragmentNotAllowed);
    }
    Ok(())
}

/// Applies the common URI checks plus `file:` path-byte restrictions.
fn validate_file_url(url: &Url) -> Result<(), PathUriParseError> {
    validate_common_known_uri(url)?;
    if urlencoding::decode_binary(url.path().as_bytes()).contains(&0)
        && decode_bad_path_uri(url).is_none()
    {
        return Err(PathUriParseError::InvalidFileUriPath {
            path: url.to_string(),
        });
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathUriParseError {
    #[error("invalid URI: {0}")]
    InvalidUri(#[from] url::ParseError),
    #[error("unsupported path URI scheme `{0}`")]
    UnsupportedScheme(String),
    #[error("'{path}' is invalid on '{os}'", os = OS)]
    InvalidFileUriPath { path: String },
    #[error("credentials are not allowed in path URIs")]
    CredentialsNotAllowed,
    #[error("ports are not allowed in path URIs")]
    PortNotAllowed,
    #[error("query parameters are not allowed in path URIs")]
    QueryNotAllowed,
    #[error("fragments are not allowed in path URIs")]
    FragmentNotAllowed,
    #[error("path `{0}` must resolve to a relative descendant when joining a path URI")]
    JoinPathMustBeDescendant(String),
}

/// Path syntax used to render a [`PathUri`] as an operating-system path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum PathConvention {
    Posix,
    Windows,
}

impl PathConvention {
    /// Returns the path convention used by the current process.
    #[cfg(windows)]
    pub const fn native() -> Self {
        Self::Windows
    }

    /// Returns the path convention used by the current process.
    #[cfg(unix)]
    pub const fn native() -> Self {
        Self::Posix
    }

    /// Returns the suffix of `~` paths using this grammar's separators.
    /// Named-user paths such as `~someone/private` are not home-relative.
    pub fn home_relative_suffix(self, path: &str) -> Option<&str> {
        let suffix = path.strip_prefix('~')?;
        (suffix.is_empty()
            || suffix.starts_with('/')
            || self == Self::Windows && suffix.starts_with('\\'))
        .then_some(suffix)
    }

    /// Splits absolute or relative native path text into lexical segments.
    ///
    /// POSIX paths split on `/`, while Windows paths split on both `\\` and `/`.
    /// Empty segments are retained.
    pub fn path_segments(self, path: &str) -> impl DoubleEndedIterator<Item = &str> {
        path.split(move |character| match self {
            Self::Posix => character == '/',
            Self::Windows => matches!(character, '/' | '\\'),
        })
    }
}

impl fmt::Display for PathConvention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Posix => f.write_str("POSIX"),
            Self::Windows => f.write_str("Windows"),
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
