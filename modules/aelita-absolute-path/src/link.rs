//! OS symbolic link / Windows NTFS junction inspection and Windows `.lnk`
//! (MS-SHLLINK) binary target resolution.

use crate::{
    is_path_within_root, is_windows_drive_absolute_path, lexical_normalize_path,
    paths_lexically_equal,
};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str;

/// MS-SHLLINK header size (76 bytes = `0x4C`).
const SHLLINK_HEADER_SIZE: usize = 0x4C;
/// MS-SHLLINK `LinkCLSID` `{00021401-0000-0000-C000-000000000046}`.
const SHLLINK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

const FLAG_HAS_LINK_TARGET_ID_LIST: u32 = 0x0000_0001;
const FLAG_HAS_LINK_INFO: u32 = 0x0000_0002;
const FLAG_HAS_NAME: u32 = 0x0000_0004;
const FLAG_HAS_RELATIVE_PATH: u32 = 0x0000_0008;
const FLAG_IS_UNICODE: u32 = 0x0000_0080;

const LINK_INFO_VOLUME_AND_LOCAL: u32 = 0x0000_0001;
const LINK_INFO_COMMON_NETWORK: u32 = 0x0000_0002;

/// WHATWG Windows-1252 mapping for bytes `0x80..=0x9F`.
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// Parsed target metadata from a Windows `.lnk` shell link file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LnkTargetInfo {
    /// Raw target path recorded inside the `.lnk` file (absolute or relative).
    pub raw_target: String,
    /// Target path resolved relative to the `.lnk` parent directory when relative.
    pub resolved_path: PathBuf,
}

/// Detected OS symbolic link or Windows NTFS junction along a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsLinkInfo {
    /// The path itself is a symbolic link or junction.
    Direct { target: PathBuf },
    /// An ancestor directory traversed by the path is a symbolic link or junction.
    Ancestor {
        link_ancestor: PathBuf,
        target: PathBuf,
    },
}

impl OsLinkInfo {
    /// Formats a factual link disclosure message matching read-tool diagnostics.
    #[must_use]
    pub fn format_disclosure(&self, display: &Path, canonical: &Path) -> String {
        match self {
            Self::Direct { target } => format!(
                "Symbolic link: '{}' is linked to '{}' (resolved path: '{}').",
                display.display(),
                target.display(),
                canonical.display()
            ),
            Self::Ancestor {
                link_ancestor,
                target,
            } => format!(
                "Linked path: '{}' traverses '{}' which is linked to '{}' (resolved path: '{}').",
                display.display(),
                link_ancestor.display(),
                target.display(),
                canonical.display()
            ),
        }
    }
}

/// Detected broken OS symbolic link or broken directory link along a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokenLinkInfo {
    /// The path itself is a broken symbolic link.
    Direct { target: PathBuf },
    /// An ancestor directory is a broken link.
    Ancestor {
        link_ancestor: PathBuf,
        target: PathBuf,
    },
}

impl BrokenLinkInfo {
    /// Formats a factual broken-link error message matching read-tool diagnostics.
    #[must_use]
    pub fn format_error(&self, display: &Path) -> String {
        match self {
            Self::Direct { target } => format!(
                "Error: {} is a broken symbolic link linked to '{}', which does not exist.",
                display.display(),
                target.display()
            ),
            Self::Ancestor {
                link_ancestor,
                target,
            } => format!(
                "Error: {} traverses broken link '{}' linked to '{}', which does not exist.",
                display.display(),
                link_ancestor.display(),
                target.display()
            ),
        }
    }
}

/// Inspect whether `logical` itself or any workspace-local ancestor directory is
/// an OS symbolic link or Windows NTFS junction.
#[must_use]
pub fn inspect_os_link(cwd: &Path, logical: &Path) -> Option<OsLinkInfo> {
    let norm_logical = lexical_normalize_path(logical);
    if let Ok(direct_target) = fs::read_link(&norm_logical) {
        return Some(OsLinkInfo::Direct {
            target: dunce::simplified(&direct_target).to_path_buf(),
        });
    }

    for ancestor in candidate_link_ancestors(cwd, &norm_logical) {
        if let Ok(anc_target) = fs::read_link(&ancestor) {
            return Some(OsLinkInfo::Ancestor {
                link_ancestor: ancestor,
                target: dunce::simplified(&anc_target).to_path_buf(),
            });
        }
    }

    None
}

/// Inspect whether a missing path is a broken OS symlink or traverses a broken
/// directory link.
#[must_use]
pub fn inspect_broken_link(cwd: &Path, logical: &Path) -> Option<BrokenLinkInfo> {
    let norm_logical = lexical_normalize_path(logical);
    if let Ok(direct_target) = fs::read_link(&norm_logical) {
        return Some(BrokenLinkInfo::Direct {
            target: dunce::simplified(&direct_target).to_path_buf(),
        });
    }

    for ancestor in candidate_link_ancestors(cwd, &norm_logical) {
        if let Ok(anc_target) = fs::read_link(&ancestor)
            && fs::metadata(&ancestor).is_err()
        {
            return Some(BrokenLinkInfo::Ancestor {
                link_ancestor: ancestor,
                target: dunce::simplified(&anc_target).to_path_buf(),
            });
        }
    }

    None
}

/// Detect whether `logical` itself or any workspace-local ancestor directory is
/// an OS symbolic link or Windows NTFS junction, returning a factual disclosure note.
#[must_use]
pub fn detect_os_link_info(
    cwd: &Path,
    logical: &Path,
    canonical: &Path,
    display: &Path,
) -> Option<String> {
    inspect_os_link(cwd, logical).map(|info| info.format_disclosure(display, canonical))
}

/// Check whether a `NotFound` path is a broken OS symlink or traverses a broken directory link.
#[must_use]
pub fn detect_broken_link_message(cwd: &Path, logical: &Path, display: &Path) -> Option<String> {
    inspect_broken_link(cwd, logical).map(|info| info.format_error(display))
}

/// Collect intermediate directory prefixes of `norm_logical` that should be
/// inspected for links without triggering false positives on OS-level root
/// aliases above `cwd` (such as macOS `/var` -> `/private/var`).
#[must_use]
pub fn candidate_link_ancestors(cwd: &Path, norm_logical: &Path) -> Vec<PathBuf> {
    let norm_cwd = lexical_normalize_path(cwd);
    let mut ancestors = Vec::new();
    let Some(parent) = norm_logical.parent() else {
        return ancestors;
    };

    if is_path_within_root(norm_logical, &norm_cwd) {
        let mut cur = parent;
        while !paths_lexically_equal(cur, &norm_cwd) && is_path_within_root(cur, &norm_cwd) {
            ancestors.push(cur.to_path_buf());
            let Some(next) = cur.parent() else {
                break;
            };
            cur = next;
        }
        ancestors.reverse();
        return ancestors;
    }

    let mut built = PathBuf::new();
    for comp in parent.components() {
        built.push(comp.as_os_str());
        if matches!(comp, Component::Normal(_)) && !is_unix_system_alias(&built) {
            ancestors.push(built.clone());
        }
    }
    ancestors
}

fn is_unix_system_alias(path: &Path) -> bool {
    #[cfg(unix)]
    {
        matches!(
            path.to_str(),
            Some("/var" | "/tmp" | "/etc" | "/bin" | "/sbin" | "/lib" | "/lib64")
        )
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Return `true` when `bytes` begins with the exact 20-byte MS-SHLLINK header
/// (`0x4C` + `LinkCLSID`) and has at least a complete 76-byte header.
#[must_use]
pub fn is_windows_lnk(bytes: &[u8]) -> bool {
    bytes.len() >= SHLLINK_HEADER_SIZE
        && bytes.get(0..4) == Some(&[0x4C, 0x00, 0x00, 0x00])
        && bytes.get(4..20) == Some(&SHLLINK_CLSID)
}

/// Parse a Windows `.lnk` (MS-SHLLINK) binary to extract its linked target path.
#[must_use]
pub fn parse_windows_lnk_target(bytes: &[u8], lnk_path: &Path) -> Option<LnkTargetInfo> {
    if !is_windows_lnk(bytes) {
        return None;
    }
    let flags = read_u32_le(bytes, 20)?;
    let mut pos = SHLLINK_HEADER_SIZE;

    if flags & FLAG_HAS_LINK_TARGET_ID_LIST != 0 {
        let id_list_size = usize::from(read_u16_le(bytes, pos)?);
        pos = pos.checked_add(2)?.checked_add(id_list_size)?;
        if pos > bytes.len() {
            return None;
        }
    }

    if flags & FLAG_HAS_LINK_INFO != 0 {
        let link_info_size = read_u32_usize(bytes, pos)?;
        let link_info_end = pos.checked_add(link_info_size)?;
        let link_info = bytes.get(pos..link_info_end)?;
        if let Some(raw_target) = parse_link_info_target(link_info) {
            let resolved_path = resolve_lnk_path_relative(&raw_target, lnk_path);
            return Some(LnkTargetInfo {
                raw_target,
                resolved_path,
            });
        }
        pos = link_info_end;
    }

    // Fallback to `StringData` `RELATIVE_PATH` when `LinkInfo` is absent or empty.
    let is_unicode = flags & FLAG_IS_UNICODE != 0;
    if flags & FLAG_HAS_NAME != 0 {
        pos = skip_counted_string(bytes, pos, is_unicode)?;
    }
    if flags & FLAG_HAS_RELATIVE_PATH != 0 {
        let (rel, _) = read_counted_string(bytes, pos, is_unicode)?;
        let trimmed = rel.trim();
        if !trimmed.is_empty() {
            let resolved_path = resolve_lnk_path_relative(trimmed, lnk_path);
            return Some(LnkTargetInfo {
                raw_target: trimmed.to_owned(),
                resolved_path,
            });
        }
    }

    None
}

fn parse_link_info_target(link_info: &[u8]) -> Option<String> {
    if link_info.len() < 28 {
        return None;
    }
    let header_size = read_u32_usize(link_info, 4)?;
    let info_flags = read_u32_le(link_info, 8)?;
    let local_base_offset = read_u32_usize(link_info, 16)?;
    let common_net_offset = read_u32_usize(link_info, 20)?;
    let common_suffix_offset = read_u32_usize(link_info, 24)?;

    if info_flags & LINK_INFO_VOLUME_AND_LOCAL != 0 {
        // Prefer Unicode offsets when LinkInfoHeaderSize >= 0x24.
        if header_size >= 0x24 {
            let unicode_base_offset = read_u32_usize(link_info, 28)?;
            let unicode_suffix_offset = read_u32_usize(link_info, 32)?;
            if unicode_base_offset > 0
                && let Some(base) = read_nul_utf16le(link_info, unicode_base_offset)
                && !base.is_empty()
            {
                let suffix = if unicode_suffix_offset > 0 {
                    read_nul_utf16le(link_info, unicode_suffix_offset)
                } else {
                    None
                };
                return Some(join_lnk_base_and_suffix(&base, suffix.as_deref()));
            }
        }
        if local_base_offset > 0
            && let Some(base) = read_nul_ansi(link_info, local_base_offset)
            && !base.is_empty()
        {
            let suffix = if common_suffix_offset > 0 {
                read_nul_ansi(link_info, common_suffix_offset)
            } else {
                None
            };
            return Some(join_lnk_base_and_suffix(&base, suffix.as_deref()));
        }
    }

    if info_flags & LINK_INFO_COMMON_NETWORK != 0 && common_net_offset > 0 {
        let net_slice = link_info.get(common_net_offset..)?;
        if net_slice.len() >= 20 {
            let net_name_offset = read_u32_usize(net_slice, 8)?;
            if let Some(share) = read_nul_ansi(net_slice, net_name_offset)
                && !share.is_empty()
            {
                let suffix = if common_suffix_offset > 0 {
                    read_nul_ansi(link_info, common_suffix_offset)
                } else {
                    None
                };
                return Some(join_lnk_base_and_suffix(&share, suffix.as_deref()));
            }
        }
    }

    None
}

fn join_lnk_base_and_suffix(base: &str, suffix: Option<&str>) -> String {
    match suffix.filter(|s| !s.is_empty()) {
        None => base.to_owned(),
        Some(tail) => {
            if base.ends_with(['\\', '/']) || tail.starts_with(['\\', '/']) {
                format!("{base}{tail}")
            } else {
                format!("{base}\\{tail}")
            }
        }
    }
}

fn resolve_lnk_path_relative(raw: &str, lnk_path: &Path) -> PathBuf {
    let raw_path = Path::new(raw);
    if raw_path.is_absolute() || is_windows_drive_absolute_path(raw) || raw.starts_with(r"\\") {
        return raw_path.to_path_buf();
    }
    match lnk_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(raw_path),
        _ => raw_path.to_path_buf(),
    }
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let [b0, b1] = *bytes.get(offset..end)? else {
        return None;
    };
    Some(u16::from_le_bytes([b0, b1]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let [b0, b1, b2, b3] = *bytes.get(offset..end)? else {
        return None;
    };
    Some(u32::from_le_bytes([b0, b1, b2, b3]))
}

#[allow(clippy::manual_ok_err)]
fn read_u32_usize(bytes: &[u8], offset: usize) -> Option<usize> {
    match usize::try_from(read_u32_le(bytes, offset)?) {
        Ok(value) => Some(value),
        Err(_err) => None,
    }
}

fn decode_utf8_or_windows_1252(raw: &[u8]) -> String {
    match str::from_utf8(raw) {
        Ok(utf8) => utf8.to_owned(),
        Err(_) => {
            let mut out = String::with_capacity(raw.len());
            for &byte in raw {
                if (0x80..=0x9F).contains(&byte) {
                    out.push(CP1252_80_9F[usize::from(byte - 0x80)]);
                } else {
                    out.push(char::from(byte));
                }
            }
            out
        }
    }
}

fn read_nul_ansi(bytes: &[u8], offset: usize) -> Option<String> {
    let tail = bytes.get(offset..)?;
    let nul_pos = tail.iter().position(|&b| b == 0)?;
    let raw = tail.get(..nul_pos)?;
    Some(decode_utf8_or_windows_1252(raw))
}

fn read_nul_utf16le(bytes: &[u8], offset: usize) -> Option<String> {
    let tail = bytes.get(offset..)?;
    let mut units = Vec::new();
    let mut idx = 0;
    while let Some(pair) = tail.get(idx..idx + 2) {
        let [b0, b1] = *pair else {
            return None;
        };
        let code_unit = u16::from_le_bytes([b0, b1]);
        if code_unit == 0 {
            return Some(String::from_utf16_lossy(&units));
        }
        units.push(code_unit);
        idx += 2;
    }
    None
}

fn skip_counted_string(bytes: &[u8], pos: usize, is_unicode: bool) -> Option<usize> {
    let count = usize::from(read_u16_le(bytes, pos)?);
    let char_size = if is_unicode { 2 } else { 1 };
    let byte_len = count.checked_mul(char_size)?;
    let end = pos.checked_add(2)?.checked_add(byte_len)?;
    (end <= bytes.len()).then_some(end)
}

fn read_counted_string(bytes: &[u8], pos: usize, is_unicode: bool) -> Option<(String, usize)> {
    let count = usize::from(read_u16_le(bytes, pos)?);
    let char_size = if is_unicode { 2 } else { 1 };
    let byte_len = count.checked_mul(char_size)?;
    let start = pos.checked_add(2)?;
    let end = start.checked_add(byte_len)?;
    let raw = bytes.get(start..end)?;
    if is_unicode {
        let mut units = Vec::with_capacity(count);
        for &arr in raw.as_chunks::<2>().0 {
            units.push(u16::from_le_bytes(arr));
        }
        Some((String::from_utf16_lossy(&units), end))
    } else {
        Some((decode_utf8_or_windows_1252(raw), end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::iter;
    use tempfile::tempdir;

    fn make_shllink_header(flags: u32) -> Vec<u8> {
        let mut buf = vec![0u8; SHLLINK_HEADER_SIZE];
        buf[0..4].copy_from_slice(&[0x4C, 0x00, 0x00, 0x00]);
        buf[4..20].copy_from_slice(&SHLLINK_CLSID);
        buf[20..24].copy_from_slice(&flags.to_le_bytes());
        buf
    }

    #[test]
    fn windows_lnk_magic_check() {
        let valid = make_shllink_header(0);
        assert!(is_windows_lnk(&valid));
        assert!(!is_windows_lnk(&valid[..SHLLINK_HEADER_SIZE - 1]));
        assert!(!is_windows_lnk(b"not a lnk file"));
    }

    #[test]
    fn parse_windows_lnk_local_ansi_and_suffix() {
        let mut buf = make_shllink_header(FLAG_HAS_LINK_INFO);
        let base = b"C:\\Projects\\aelita\0";
        let suffix = b"README.md\0";
        let header_size: u32 = 28;
        let local_base_offset = header_size;
        let common_suffix_offset = local_base_offset + base.len() as u32;
        let link_info_size = common_suffix_offset + suffix.len() as u32;

        buf.extend_from_slice(&link_info_size.to_le_bytes());
        buf.extend_from_slice(&header_size.to_le_bytes());
        buf.extend_from_slice(&LINK_INFO_VOLUME_AND_LOCAL.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // volume_id_offset
        buf.extend_from_slice(&local_base_offset.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // common_net_offset
        buf.extend_from_slice(&common_suffix_offset.to_le_bytes());
        buf.extend_from_slice(base);
        buf.extend_from_slice(suffix);

        let parsed = parse_windows_lnk_target(&buf, Path::new(r"C:\Desktop\readme.lnk"))
            .expect("should parse local ANSI LinkInfo");
        assert_eq!(
            parsed,
            LnkTargetInfo {
                raw_target: r"C:\Projects\aelita\README.md".to_owned(),
                resolved_path: PathBuf::from(r"C:\Projects\aelita\README.md"),
            }
        );
    }

    #[test]
    fn parse_windows_lnk_local_unicode_preferred() {
        let mut buf = make_shllink_header(FLAG_HAS_LINK_INFO);
        let ansi_base = b"C:\\fallback\0";
        let utf16_base: Vec<u8> = "C:\\文档"
            .encode_utf16()
            .chain(iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        let utf16_suffix: Vec<u8> = "笔记.md"
            .encode_utf16()
            .chain(iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();

        let header_size: u32 = 0x24;
        let local_base_offset = header_size;
        let unicode_base_offset = local_base_offset + ansi_base.len() as u32;
        let unicode_suffix_offset = unicode_base_offset + utf16_base.len() as u32;
        let link_info_size = unicode_suffix_offset + utf16_suffix.len() as u32;

        buf.extend_from_slice(&link_info_size.to_le_bytes());
        buf.extend_from_slice(&header_size.to_le_bytes());
        buf.extend_from_slice(&LINK_INFO_VOLUME_AND_LOCAL.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&local_base_offset.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&unicode_base_offset.to_le_bytes());
        buf.extend_from_slice(&unicode_suffix_offset.to_le_bytes());
        buf.extend_from_slice(ansi_base);
        buf.extend_from_slice(&utf16_base);
        buf.extend_from_slice(&utf16_suffix);

        let parsed = parse_windows_lnk_target(&buf, Path::new(r"C:\Desktop\note.lnk"))
            .expect("should parse local Unicode LinkInfo");
        assert_eq!(parsed.raw_target, r"C:\文档\笔记.md");
        assert_eq!(parsed.resolved_path, PathBuf::from(r"C:\文档\笔记.md"));
    }

    #[test]
    fn parse_windows_lnk_network_share() {
        let mut buf = make_shllink_header(FLAG_HAS_LINK_INFO);
        let share = b"\\\\fileserver\\docs\0";
        let suffix = b"spec.pdf\0";

        let header_size: u32 = 28;
        let common_net_offset = header_size;
        let net_name_offset: u32 = 20;
        let net_block_size = net_name_offset + share.len() as u32;
        let common_suffix_offset = common_net_offset + net_block_size;
        let link_info_size = common_suffix_offset + suffix.len() as u32;

        buf.extend_from_slice(&link_info_size.to_le_bytes());
        buf.extend_from_slice(&header_size.to_le_bytes());
        buf.extend_from_slice(&LINK_INFO_COMMON_NETWORK.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&common_net_offset.to_le_bytes());
        buf.extend_from_slice(&common_suffix_offset.to_le_bytes());

        // CommonNetworkRelativeLink header (20 bytes)
        buf.extend_from_slice(&net_block_size.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // flags
        buf.extend_from_slice(&net_name_offset.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // device_name_offset
        buf.extend_from_slice(&0u32.to_le_bytes()); // provider_type
        buf.extend_from_slice(share);
        buf.extend_from_slice(suffix);

        let parsed = parse_windows_lnk_target(&buf, Path::new(r"C:\Desktop\net.lnk"))
            .expect("should parse network LinkInfo");
        assert_eq!(parsed.raw_target, r"\\fileserver\docs\spec.pdf");
        assert_eq!(
            parsed.resolved_path,
            PathBuf::from(r"\\fileserver\docs\spec.pdf")
        );
    }

    #[test]
    fn parse_windows_lnk_string_data_relative_fallback() {
        let flags =
            FLAG_HAS_LINK_TARGET_ID_LIST | FLAG_HAS_NAME | FLAG_HAS_RELATIVE_PATH | FLAG_IS_UNICODE;
        let mut buf = make_shllink_header(flags);
        // Empty ID list of 2 bytes payload
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&[0x00, 0x00]);
        // NAME string ("desc")
        let name: Vec<u16> = "desc".encode_utf16().collect();
        buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
        for unit in name {
            buf.extend_from_slice(&unit.to_le_bytes());
        }
        // RELATIVE_PATH string ("..\\target.txt")
        let rel: Vec<u16> = r"..\target.txt".encode_utf16().collect();
        buf.extend_from_slice(&(rel.len() as u16).to_le_bytes());
        for unit in rel {
            buf.extend_from_slice(&unit.to_le_bytes());
        }

        let lnk_path = Path::new("/workspace/sub/shortcut.lnk");
        let parsed =
            parse_windows_lnk_target(&buf, lnk_path).expect("should parse relative StringData");
        assert_eq!(parsed.raw_target, r"..\target.txt");
        assert_eq!(
            parsed.resolved_path,
            Path::new("/workspace/sub").join(r"..\target.txt")
        );
    }

    #[test]
    fn decode_windows_1252_maps_special_range() {
        // 0x80 = Euro, 0x93 = left double quote, 0xE9 = latin small e with acute
        let decoded = decode_utf8_or_windows_1252(&[0x80, 0x93, b'a', 0xE9]);
        assert_eq!(decoded, "\u{20AC}\u{201C}a\u{00E9}");
    }

    #[test]
    fn candidate_link_ancestors_stays_inside_cwd() {
        let cwd = Path::new("/work/repo");
        let logical = Path::new("/work/repo/a/b/file.txt");
        assert_eq!(
            candidate_link_ancestors(cwd, logical),
            vec![
                PathBuf::from("/work/repo/a"),
                PathBuf::from("/work/repo/a/b")
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn detects_direct_ancestor_and_broken_unix_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().expect("tempdir");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize");
        let real_dir = root.join("real");
        fs::create_dir(&real_dir).expect("mkdir real");
        let target_file = real_dir.join("target.txt");
        fs::write(&target_file, "ok").expect("write target");

        let direct_link = root.join("direct.txt");
        symlink(&target_file, &direct_link).expect("symlink direct");
        assert_eq!(
            inspect_os_link(&root, &direct_link),
            Some(OsLinkInfo::Direct {
                target: target_file.clone(),
            })
        );

        let dir_link = root.join("linked_dir");
        symlink(&real_dir, &dir_link).expect("symlink dir");
        let nested_via_link = dir_link.join("target.txt");
        assert_eq!(
            inspect_os_link(&root, &nested_via_link),
            Some(OsLinkInfo::Ancestor {
                link_ancestor: dir_link,
                target: real_dir,
            })
        );

        let broken_link = root.join("broken.txt");
        let missing = root.join("does_not_exist.txt");
        symlink(&missing, &broken_link).expect("symlink broken");
        assert_eq!(
            inspect_broken_link(&root, &broken_link),
            Some(BrokenLinkInfo::Direct { target: missing })
        );
    }

    #[cfg(windows)]
    #[test]
    fn detects_windows_junction_ancestor() {
        use std::process::Command;

        let tmp = tempdir().expect("tempdir");
        let root = dunce::canonicalize(tmp.path()).expect("canonicalize");
        let real_dir = root.join("real");
        fs::create_dir(&real_dir).expect("mkdir real");
        let target_file = real_dir.join("target.txt");
        fs::write(&target_file, "ok").expect("write target");

        let junction = root.join("linked_dir");
        let output = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junction)
            .arg(&real_dir)
            .output()
            .expect("run mklink /J");
        assert!(output.status.success(), "mklink /J failed");

        let nested = junction.join("target.txt");
        let info = inspect_os_link(&root, &nested).expect("should detect junction ancestor");
        assert_eq!(
            info,
            OsLinkInfo::Ancestor {
                link_ancestor: junction.clone(),
                target: real_dir,
            }
        );
        let note =
            detect_os_link_info(&root, &nested, &target_file, &nested).expect("disclosure message");
        assert!(note.contains("Linked path:"));
        assert!(note.contains(&junction.display().to_string()));
    }
}
