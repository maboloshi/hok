//! PE executable introspection — subsystem detection and version resources.
//!
//! hok picks the shim variant for an `.exe` target based on its PE
//! subsystem: GUI targets get the GUI-subsystem shim (no console window on
//! double-click), console targets get the console shim (the invoking shell
//! waits, so interactive children keep working).
//!
//! The shim body declares its version and capabilities in a PE `VERSIONINFO`
//! resource, which is also where Scoop's `Get-ShimFeatures`
//! (`lib/shim.ps1`) reads them. [`version_info`] decodes the two strings hok
//! needs (`ProductVersion`/`FileVersion` and `Comments`) without FFI, so the
//! crate keeps its `unsafe_code = "deny"` stance.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

/// `IMAGE_SUBSYSTEM_WINDOWS_GUI` — target is a GUI application.
const SUBSYSTEM_WINDOWS_GUI: u16 = 2;

/// `IMAGE_DIRECTORY_ENTRY_RESOURCE` is the third data directory.
const RESOURCE_DIRECTORY_INDEX: usize = 2;

/// `RT_VERSION`: the resource type that carries `VERSIONINFO`.
const RT_VERSION: u32 = 16;

/// Read the PE `Subsystem` field of an executable.
///
/// Returns `None` when the file is missing, unreadable, or not a PE image
/// (bad MZ/PE signatures, truncated header). The field distinguishes GUI
/// (`2`) from console (`3`) targets.
pub fn subsystem(path: &Path) -> Option<u16> {
    let mut file = File::open(path).ok()?;

    // DOS header: "MZ" magic, `e_lfanew` at 0x3C.
    let mut dos = [0u8; 0x40];
    file.read_exact(&mut dos).ok()?;
    if dos[0] != b'M' || dos[1] != b'Z' {
        return None;
    }
    let pe_off = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]) as u64;

    // PE signature (4) + COFF header (20) + enough of the optional header
    // to reach `Subsystem` (offset 0x44 within both PE32 and PE32+ optional
    // headers) = 0x5C from the PE start.
    let mut buf = [0u8; 0x60];
    file.seek(SeekFrom::Start(pe_off)).ok()?;
    file.read_exact(&mut buf).ok()?;
    if &buf[..4] != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes([buf[0x5C], buf[0x5D]]))
}

/// Whether the executable at `path` is a GUI-subsystem image.
///
/// Files that cannot be read (missing, non-PE, truncated, …) are treated as
/// **not** GUI — callers then fall back to the console shim variant, which
/// keeps interactive children working at the cost of a console flash when
/// double-clicked.
pub fn is_gui(path: &Path) -> bool {
    subsystem(path) == Some(SUBSYSTEM_WINDOWS_GUI)
}

/// Read the PE `Machine` field (`IMAGE_FILE_MACHINE_*`) of an executable.
///
/// Used to check that a shim template package supplies a body for this build's
/// architecture; `None` when the file is not a readable PE image.
pub fn machine(path: &Path) -> Option<u16> {
    let bytes = std::fs::read(path).ok()?;
    machine_of_bytes(&bytes)
}

/// [`machine`] for an image already in memory.
pub fn machine_of_bytes(bytes: &[u8]) -> Option<u16> {
    let pe_off = pe_offset(bytes)?;
    read_u16(bytes, pe_off + 4)
}

/// Overwrite the PE `Subsystem` field in an image held in memory.
///
/// A template package ships one body; Scoop flips its subsystem to match the
/// target (`Set-PESubsystem`), and hok does the same for a configured template
/// instead of carrying two builds of it. A short or non-PE buffer is left
/// untouched.
pub fn set_subsystem(bytes: &mut [u8], subsystem: u16) {
    let Some(pe_off) = pe_offset(bytes) else {
        return;
    };
    let at = pe_off + 0x5C;
    if at + 1 < bytes.len() {
        bytes[at..at + 2].copy_from_slice(&subsystem.to_le_bytes());
    }
}

// ─── VERSIONINFO resource ────────────────────────────────────────────────────

/// The strings a shim body declares about itself.
///
/// Scoop's `Get-ShimFeatures` (`lib/shim.ps1`) reads `ProductVersion` (falling
/// back to `FileVersion`) plus the `Comments` field, which carries the
/// capability list as `Features: <flag> <flag> …`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionInfo {
    pub product_version: Option<String>,
    pub file_version: Option<String>,
    pub comments: Option<String>,
}

impl VersionInfo {
    /// The body version `shim info -v` displays: `ProductVersion`, else
    /// `FileVersion` — the same order as Scoop's `Get-ShimFeatures`.
    pub fn version(&self) -> Option<&str> {
        self.product_version
            .as_deref()
            .or(self.file_version.as_deref())
    }

    /// The capability flags declared in `Comments`.
    ///
    /// Mirrors Scoop's `$Comments -match 'Features:\s*(.*)$'`: the match is
    /// case-insensitive and runs to the end of the line, then the list is
    /// whitespace-split. An absent `Features:` marker yields no flags, which
    /// callers render as `unknown`.
    pub fn features(&self) -> Vec<String> {
        let Some(comments) = self.comments.as_deref() else {
            return Vec::new();
        };
        let lower = comments.to_ascii_lowercase();
        let Some(at) = lower.find("features:") else {
            return Vec::new();
        };
        comments[at + "features:".len()..]
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }
}

/// Read the `VERSIONINFO` strings of the executable at `path`.
///
/// Returns `None` when the file is missing, unreadable, not a PE image, has no
/// resource directory, or its version resource is malformed. A PE image whose
/// resource exists but carries none of the three strings still yields
/// `Some(VersionInfo::default())` — that is a valid "body without a
/// declaration", which callers render as `unknown`.
pub fn version_info(path: &Path) -> Option<VersionInfo> {
    let bytes = std::fs::read(path).ok()?;
    version_info_from_bytes(&bytes)
}

/// Decode `VERSIONINFO` from an in-memory PE image (see [`version_info`]).
pub fn version_info_from_bytes(bytes: &[u8]) -> Option<VersionInfo> {
    let sections = section_headers(bytes)?;
    let (resource_off, resource_size) = resource_directory(bytes, &sections)?;
    let data = version_resource_data(bytes, &sections, resource_off, resource_size)?;
    let strings = parse_version_strings(data);
    Some(VersionInfo {
        product_version: lookup(&strings, "ProductVersion"),
        file_version: lookup(&strings, "FileVersion"),
        comments: lookup(&strings, "Comments"),
    })
}

/// SHA-256 of an executable in Scoop's `Get-ShimBodyHash` form: the PE
/// subsystem field is zeroed first, because the GUI variant is the same body
/// with that field flipped.
pub fn body_hash(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(body_hash_bytes(&bytes))
}

/// [`body_hash`] for an image already in memory.
pub fn body_hash_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut image = bytes.to_vec();
    // `$subsystem = ToInt32($bytes, 0x3C) + 92`, zeroed when both bytes are in
    // range — the same guard Scoop uses.
    if let Some(pe_off) = image.get(0x3C..0x40) {
        let pe_off = u32::from_le_bytes([pe_off[0], pe_off[1], pe_off[2], pe_off[3]]) as usize;
        let at = pe_off + 0x5C;
        if at + 1 < image.len() {
            image[at] = 0;
            image[at + 1] = 0;
        }
    }
    let digest = Sha256::digest(&image);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Locate the resource directory: `(file offset, size)` from the optional
/// header's third data directory entry.
fn resource_directory(bytes: &[u8], sections: &[Section]) -> Option<(usize, usize)> {
    let data_dirs = data_directory_offset(bytes)?;
    let entry = data_dirs + RESOURCE_DIRECTORY_INDEX * 8;
    let rva = read_u32(bytes, entry)?;
    let size = read_u32(bytes, entry + 4)?;
    if rva == 0 || size == 0 {
        return None;
    }
    Some((rva_to_offset(sections, rva)?, size as usize))
}

/// Walk `RT_VERSION` → id `1` → first language and return the resource blob.
///
/// Directory entries store offsets relative to the resource directory, not
/// RVAs, so every descent adds `resource_off`.
fn version_resource_data<'a>(
    bytes: &'a [u8],
    sections: &[Section],
    resource_off: usize,
    resource_size: usize,
) -> Option<&'a [u8]> {
    let version_type = directory_entry(bytes, resource_off, RT_VERSION)?;
    if version_type & 0x8000_0000 == 0 {
        return None; // the version type must be a directory
    }
    let type_off = resource_off + (version_type & 0x7FFF_FFFF) as usize;

    let version_id = directory_entry(bytes, type_off, 1)?;
    if version_id & 0x8000_0000 == 0 {
        return None; // the resource id must be a directory
    }
    let id_off = resource_off + (version_id & 0x7FFF_FFFF) as usize;

    // Any language entry describes the same strings; hok's resource uses 0x0409
    // and Scoop's uses 0x0409 too, but the first entry is all callers need.
    let language = first_directory_entry(bytes, id_off)?;
    let data_entry = resource_off + (language & 0x7FFF_FFFF) as usize;
    let rva = read_u32(bytes, data_entry)?;
    let size = read_u32(bytes, data_entry + 4)?;
    let start = rva_to_offset(sections, rva)?;
    let end = start.checked_add(size as usize)?;

    // Bound the blob by the resource directory as well, so a corrupt entry
    // cannot read outside `.rsrc`.
    let resource_end = resource_off.checked_add(resource_size)?;
    (end <= resource_end.min(bytes.len())).then(|| bytes.get(start..end))?
}

/// Offset of the first directory entry with the given id, or `None`.
fn directory_entry(bytes: &[u8], dir_off: usize, id: u32) -> Option<u32> {
    let named = read_u16(bytes, dir_off + 12)? as usize;
    let ids = read_u16(bytes, dir_off + 14)? as usize;
    for index in 0..named + ids {
        let at = dir_off + 16 + index * 8;
        let name = read_u32(bytes, at)?;
        // Named entries set the high bit; only id-keyed entries compare.
        if name & 0x8000_0000 == 0 && name == id {
            return read_u32(bytes, at + 4);
        }
    }
    None
}

/// Offset of the first entry in a directory, whatever its id.
fn first_directory_entry(bytes: &[u8], dir_off: usize) -> Option<u32> {
    let named = read_u16(bytes, dir_off + 12)? as usize;
    let ids = read_u16(bytes, dir_off + 14)? as usize;
    if named + ids == 0 {
        return None;
    }
    read_u32(bytes, dir_off + 16 + 4)
}

/// File offset of the optional header's data directory array.
fn data_directory_offset(bytes: &[u8]) -> Option<usize> {
    let pe_off = pe_offset(bytes)?;
    let opt_off = pe_off + 24;
    let magic = read_u16(bytes, opt_off)?;
    // PE32 and PE32+ differ only in the size of the base-of-data fields before
    // the data directories.
    let dd_off = match magic {
        0x10B => opt_off + 96,
        0x20B => opt_off + 112,
        _ => return None,
    };
    (dd_off + 16 * 8 <= bytes.len()).then_some(dd_off)
}

fn pe_offset(bytes: &[u8]) -> Option<usize> {
    let dos = bytes.get(..0x40)?;
    if dos[0] != b'M' || dos[1] != b'Z' {
        return None;
    }
    let pe_off = u32::from_le_bytes([dos[0x3C], dos[0x3D], dos[0x3E], dos[0x3F]]) as usize;
    (bytes.get(pe_off..pe_off + 4)? == b"PE\0\0").then_some(pe_off)
}

#[derive(Clone, Copy)]
struct Section {
    va: u32,
    vsize: u32,
    raw_size: u32,
    raw_ptr: u32,
}

fn section_headers(bytes: &[u8]) -> Option<Vec<Section>> {
    let pe_off = pe_offset(bytes)?;
    let count = read_u16(bytes, pe_off + 6)? as usize;
    let opt_size = read_u16(bytes, pe_off + 20)? as usize;
    let table = pe_off + 24 + opt_size;
    let mut sections = Vec::with_capacity(count);
    for index in 0..count {
        let at = table + index * 40;
        sections.push(Section {
            vsize: read_u32(bytes, at + 8)?,
            va: read_u32(bytes, at + 12)?,
            raw_size: read_u32(bytes, at + 16)?,
            raw_ptr: read_u32(bytes, at + 20)?,
        });
    }
    Some(sections)
}

fn rva_to_offset(sections: &[Section], rva: u32) -> Option<usize> {
    for section in sections {
        let span = section.vsize.max(section.raw_size);
        if rva >= section.va && rva < section.va.saturating_add(span) {
            return Some((rva - section.va + section.raw_ptr) as usize);
        }
    }
    None
}

// ─── VS_VERSIONINFO blocks ──────────────────────────────────────────────────

/// One node of the `VS_VERSIONINFO` tree.
///
/// The tree is `VS_VERSION_INFO` → (`StringFileInfo` → string table → string
/// entries). Only the strings matter here, so the fixed file info and
/// `VarFileInfo` are parsed structurally but never interpreted.
struct VersionBlock {
    key: String,
    value: Vec<u8>,
    children: Vec<VersionBlock>,
}

/// Collect every string-table value, keyed by its name (`ProductVersion`, …).
fn parse_version_strings(data: &[u8]) -> Vec<(String, String)> {
    let mut strings = Vec::new();
    let Some(root) = parse_version_block(data, 0) else {
        return strings;
    };
    for family in &root.children {
        if !family.key.eq_ignore_ascii_case("StringFileInfo") {
            continue;
        }
        for table in &family.children {
            for entry in &table.children {
                strings.push((entry.key.clone(), decode_utf16_value(&entry.value)));
            }
        }
    }
    strings
}

/// Parse one `VS_VERSIONINFO` block: `wLength`, `wValueLength`, `wType`, a
/// NUL-terminated UTF-16 key, an aligned value, then aligned child blocks.
fn parse_version_block(data: &[u8], start: usize) -> Option<VersionBlock> {
    let length = read_u16(data, start)? as usize;
    let value_length = read_u16(data, start + 2)? as usize;
    let value_type = read_u16(data, start + 4)?;
    if length < 6 {
        return None;
    }
    let end = start.checked_add(length)?;
    if end > data.len() {
        return None;
    }

    let (key, key_end) = read_utf16z(data, start + 6)?;
    if key_end > end {
        return None;
    }

    // `wType` 1 means text, so `wValueLength` counts UTF-16 units; otherwise it
    // counts bytes (the fixed file info of `VS_VERSION_INFO`).
    let value_start = align4(key_end);
    let value_bytes = if value_type == 1 {
        value_length.checked_mul(2)?
    } else {
        value_length
    };
    let value_end = value_start.checked_add(value_bytes)?;
    if value_end > end {
        return None;
    }
    let value = data.get(value_start..value_end)?.to_vec();

    let mut children = Vec::new();
    let mut pos = align4(value_end);
    while pos + 6 <= end {
        let child_length = read_u16(data, pos)? as usize;
        if child_length == 0 {
            break;
        }
        children.push(parse_version_block(data, pos)?);
        let next = align4(pos.checked_add(child_length)?);
        if next <= pos {
            return None;
        }
        pos = next;
    }

    Some(VersionBlock {
        key,
        value,
        children,
    })
}

/// Round up to the next 4-byte boundary — block values and children are
/// DWORD-aligned.
fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    Some(u16::from_le_bytes(data.get(at..end)?.try_into().ok()?))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(data.get(at..end)?.try_into().ok()?))
}

/// Read a NUL-terminated UTF-16 string; returns it plus the offset just past
/// the terminator.
fn read_utf16z(data: &[u8], start: usize) -> Option<(String, usize)> {
    let mut units = Vec::new();
    let mut at = start;
    loop {
        let unit = read_u16(data, at)?;
        at += 2;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    Some((String::from_utf16_lossy(&units), at))
}

/// Decode a string entry's value, stopping at the terminating NUL it includes
/// in `wValueLength`.
fn decode_utf16_value(bytes: &[u8]) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units = pairs
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

/// Case-insensitive string-table lookup; Scoop's `$VersionInfo` property names
/// are case-insensitive too.
fn lookup(strings: &[(String, String)], key: &str) -> Option<String> {
    strings
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subsystem_gui() {
        let dir = crate::test_utils::tmpdir("pe_subsystem_gui");
        let exe = dir.join("app.exe");
        crate::test_utils::write_fake_pe(&exe, 2);
        assert_eq!(subsystem(&exe), Some(2));
        assert!(is_gui(&exe));
    }

    #[test]
    fn test_subsystem_console() {
        let dir = crate::test_utils::tmpdir("pe_subsystem_console");
        let exe = dir.join("app.exe");
        crate::test_utils::write_fake_pe(&exe, 3);
        assert_eq!(subsystem(&exe), Some(3));
        assert!(!is_gui(&exe));
    }

    #[test]
    fn test_not_a_pe() {
        let dir = crate::test_utils::tmpdir("pe_not_pe");
        let f = dir.join("app.exe");
        std::fs::write(&f, b"not an executable at all").unwrap();
        assert_eq!(subsystem(&f), None);
        assert!(!is_gui(&f));
    }

    #[test]
    fn test_missing_file() {
        let dir = crate::test_utils::tmpdir("pe_missing");
        assert_eq!(subsystem(&dir.join("nope.exe")), None);
        assert!(!is_gui(&dir.join("nope.exe")));
    }

    #[test]
    fn test_truncated_header() {
        let dir = crate::test_utils::tmpdir("pe_truncated");
        let f = dir.join("app.exe");
        // MZ magic but fewer than 0x40 bytes → cannot read e_lfanew
        std::fs::write(&f, b"MZ").unwrap();
        assert_eq!(subsystem(&f), None);
    }

    #[test]
    fn test_pe_off_out_of_bounds() {
        let dir = crate::test_utils::tmpdir("pe_off_oob");
        let f = dir.join("app.exe");
        let mut data = vec![0u8; 0x100];
        data[0] = b'M';
        data[1] = b'Z';
        // e_lfanew points past EOF → seek/read fails → None
        data[0x3C..0x40].copy_from_slice(&0xFFFFu32.to_le_bytes());
        std::fs::write(&f, &data).unwrap();
        assert_eq!(subsystem(&f), None);
        assert!(!is_gui(&f));
    }
}
