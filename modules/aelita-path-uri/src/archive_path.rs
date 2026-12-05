//! Virtual archive subpath (`<archive_path>!/<inner_path>`) syntax parsing and
//! Zip-Slip-safe inner member path normalization.

use thiserror::Error;

/// Parsed `<archive_path>!/<inner_path>` virtual subpath syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveMemberTarget {
    pub archive_path: String,
    pub inner_path: String,
}

/// Validation error returned by [`normalize_archive_inner_path`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ArchiveInnerPathError {
    #[error("Invalid archive member path '{raw}': parent traversal ('..') is not allowed.")]
    ParentTraversal { raw: String },
    #[error("Invalid archive member path: member path after '!/' is empty.")]
    Empty,
}

/// Enumerate candidate `<archive_path>!/<inner_path>` splits for `raw_target`.
///
/// Prefers splits whose left side ends with a known archive suffix
/// (right-to-left), followed by any remaining `!/` splits right-to-left, so
/// outer directories whose names contain `!/` do not truncate the archive path
/// prematurely.
#[must_use]
pub fn archive_member_split_candidates(raw_target: &str) -> Vec<ArchiveMemberTarget> {
    let mut archive_ext_matches: Vec<ArchiveMemberTarget> = Vec::new();
    let mut fallback_matches: Vec<ArchiveMemberTarget> = Vec::new();

    for (idx, _) in raw_target.rmatch_indices("!/") {
        let Some(archive_part) = raw_target.get(..idx) else {
            continue;
        };
        let Some(inner_part) = raw_target.get(idx + 2..) else {
            continue;
        };
        if archive_part.is_empty() {
            continue;
        }
        let target = ArchiveMemberTarget {
            archive_path: archive_part.to_owned(),
            inner_path: inner_part.to_owned(),
        };
        if has_known_archive_suffix(archive_part) {
            archive_ext_matches.push(target);
        } else {
            fallback_matches.push(target);
        }
    }

    archive_ext_matches.extend(fallback_matches);
    archive_ext_matches
}

fn has_known_archive_suffix(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".tar.gz", ".tar.zst", ".tgz", ".tzst", ".zip", ".jar", ".war", ".whl", ".tar", ".gz",
        ".gzip", ".zst", ".zstd",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

/// Split `<archive_path>!/<inner_path>` syntax if present, selecting the best
/// candidate from [`archive_member_split_candidates`].
#[must_use]
pub fn split_archive_member_syntax(raw_target: &str) -> Option<ArchiveMemberTarget> {
    archive_member_split_candidates(raw_target)
        .into_iter()
        .next()
}

/// Validate and normalize an archive member path, rejecting empty paths and
/// `..` parent traversal (Zip-Slip).
pub fn normalize_archive_inner_path(raw: &str) -> Result<String, ArchiveInnerPathError> {
    let normalized_slashes = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for segment in normalized_slashes.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                return Err(ArchiveInnerPathError::ParentTraversal {
                    raw: raw.to_owned(),
                });
            }
            valid => parts.push(valid),
        }
    }
    if parts.is_empty() {
        return Err(ArchiveInnerPathError::Empty);
    }
    Ok(parts.join("/"))
}

/// Canonicalize an archive entry name for lookup comparison by converting
/// backslashes to `/` and trimming leading `./`, leading `/`, and trailing `/`.
#[must_use]
pub fn canonicalize_archive_member_name(name: &str) -> String {
    let slashes = name.replace('\\', "/");
    let trimmed = slashes
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn split_prefers_known_archive_suffix_over_outer_bang_dir() {
        let target = "/tmp/dir!/sub/data.zip!/nested/file.txt";
        assert_eq!(
            split_archive_member_syntax(target),
            Some(ArchiveMemberTarget {
                archive_path: "/tmp/dir!/sub/data.zip".to_owned(),
                inner_path: "nested/file.txt".to_owned(),
            })
        );

        let candidates = archive_member_split_candidates(target);
        assert_eq!(
            candidates,
            vec![
                ArchiveMemberTarget {
                    archive_path: "/tmp/dir!/sub/data.zip".to_owned(),
                    inner_path: "nested/file.txt".to_owned(),
                },
                ArchiveMemberTarget {
                    archive_path: "/tmp/dir".to_owned(),
                    inner_path: "sub/data.zip!/nested/file.txt".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn split_handles_multi_part_archive_extensions_and_missing_delimiter() {
        assert_eq!(
            split_archive_member_syntax("pkg/release.tar.gz!/src/lib.rs"),
            Some(ArchiveMemberTarget {
                archive_path: "pkg/release.tar.gz".to_owned(),
                inner_path: "src/lib.rs".to_owned(),
            })
        );
        assert_eq!(split_archive_member_syntax("plain/file.txt"), None);
        assert_eq!(split_archive_member_syntax("!/empty-left.txt"), None);
    }

    #[test]
    fn normalize_archive_inner_path_normalizes_and_rejects_traversal() {
        assert_eq!(
            normalize_archive_inner_path(r"./src\.\lib.rs/"),
            Ok("src/lib.rs".to_owned())
        );
        assert_eq!(
            normalize_archive_inner_path("/a//b/./c.txt"),
            Ok("a/b/c.txt".to_owned())
        );
        assert_eq!(
            normalize_archive_inner_path("../etc/passwd"),
            Err(ArchiveInnerPathError::ParentTraversal {
                raw: "../etc/passwd".to_owned(),
            })
        );
        assert_eq!(
            normalize_archive_inner_path("a/../../b"),
            Err(ArchiveInnerPathError::ParentTraversal {
                raw: "a/../../b".to_owned(),
            })
        );
        assert_eq!(
            normalize_archive_inner_path("./"),
            Err(ArchiveInnerPathError::Empty)
        );
        assert_eq!(
            normalize_archive_inner_path(""),
            Err(ArchiveInnerPathError::Empty)
        );
    }

    #[test]
    fn canonicalize_archive_member_name_trims_slashes_and_dot_prefix() {
        assert_eq!(
            canonicalize_archive_member_name(r"./dir\sub\file.txt/"),
            "dir/sub/file.txt"
        );
        assert_eq!(
            canonicalize_archive_member_name("/leading/path/"),
            "leading/path"
        );
    }
}
