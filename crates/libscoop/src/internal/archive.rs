//! Archive extraction for downloaded packages.
//!
//! Detects the archive format from the filename extension and extracts
//! it to the target directory using external tools (7z) or built-in
//! support (zip, tar).
//!
//! # Design
//!
//! - **Format detection**: `detect_format()` maps extensions (`.7z`,
//!   `.zip`, `.tar`, `.gz`, `.xz`, etc.) to archive types.
//! - **External tools**: 7z archives use the `7z` executable; other
//!   formats are handled natively.
//! - **Path traversal protection**: Extraction checks that extracted
//!   entries do not escape the target directory (via
//!   `std::path::Component::ParentDir` checks).
//! - **Event emission**: Progress events are sent via the event bus
//!   during extraction of multi-file archives.

use std::io::{Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::Error;
use crate::error::Fallible;
use crate::event::Event;
use tokio::sync::mpsc;

/// Detect archive format from filename extension.
///
/// Single source of truth for "is this a downloadable archive?" — also used
/// by [`crate::package::operations::extract`] to decide which downloaded
/// files to decompress, so the two lists cannot drift apart.
///
/// The extension match is **case-insensitive**: upstream picks the extractor
/// with `switch -regex` (lib/decompress.ps1:25-48), which ignores case, so
/// `Foo.ZIP` / `Setup.7Z` must be extracted rather than copied into the
/// version directory as plain files.
pub(crate) fn detect_format(filename: &str) -> Option<&'static str> {
    let filename = filename.to_ascii_lowercase();
    let filename = filename.as_str();
    if filename.ends_with(".7z") {
        return Some("7z");
    }
    if filename.ends_with(".zip") || filename.ends_with(".nupkg") {
        return Some("zip");
    }
    if filename.ends_with(".tar") {
        return Some("tar");
    }
    if filename.ends_with(".tgz") || filename.ends_with(".tar.gz") || filename.ends_with(".gz") {
        return Some("gz");
    }
    if filename.ends_with(".tar.bz2") || filename.ends_with(".bz2") || filename.ends_with(".bz") {
        return Some("bz2");
    }
    if filename.ends_with(".tar.xz") || filename.ends_with(".xz") || filename.ends_with(".lzma") {
        return Some("xz");
    }
    if filename.ends_with(".rar") {
        return Some("rar");
    }
    if filename.ends_with(".lzh") {
        return Some("lzh");
    }
    if filename.ends_with(".zst") {
        return Some("zst");
    }
    if filename.ends_with(".iso") {
        return Some("iso");
    }
    if filename.ends_with(".msi") {
        return Some("msi");
    }
    None
}

/// Extract an archive file to the destination directory.
///
/// * `cache_path` — Path to the downloaded archive file.
/// * `dest_dir` — Directory to extract into.
/// * `extract_dir` — If set, only extract files under this subdirectory and
///   strip the prefix. e.g. `extract_dir = ["dir1"]` means files from
///   `dir1/sub/a.txt` → `dest_dir/sub/a.txt`.
/// * `extract_to` — If set, extract all files into this subdirectory of
///   `dest_dir`. e.g. `extract_to = ["sub"]` means all files go to
///   `dest_dir/sub/...`.
/// * `innosetup` — Whether the package is an Inno Setup installer.
pub fn extract(
    cache_path: &Path,
    dest_dir: &Path,
    extract_dir: Option<&[&str]>,
    extract_to: Option<&[&str]>,
    innosetup: bool,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    // Compute effective extract_to path (join all subdirs components)
    let effective_dest = match extract_to {
        Some(subdirs) if !subdirs.is_empty() => dest_dir.join(subdirs.join("/")),
        _ => dest_dir.to_path_buf(),
    };
    crate::internal::fs::ensure_dir(&effective_dest)?;

    if innosetup {
        return extract_innosetup_or_fallback(cache_path, &effective_dest, extract_dir, emitter);
    }

    let filename = cache_path.file_name().unwrap_or_default().to_string_lossy();
    let fmt = detect_format(&filename)
        .ok_or_else(|| Error::ExtractionFailed(format!("unknown archive format: {}", filename)))?;

    extract_by_format(fmt, cache_path, &effective_dest, extract_dir, emitter)
}

/// Dispatch a [`detect_format`] name to the in-process decoder for it.
///
/// This is the filename/signature-driven path for *downloaded* archives
/// ([`crate::package::operations::extract_archives`]); it is deliberately not
/// how a package script's `[[HOK_EXTRACT]]` marker is dispatched — a marker
/// carries an authoritative `format` field, see [`extract_by_marker_format`].
fn extract_by_format(
    fmt: &str,
    src: &Path,
    dest: &Path,
    extract_dir: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    match fmt {
        "7z" => extract_pseudo_7z(src, dest, extract_dir, emitter),
        "zip" => extract_zip(src, dest, extract_dir, emitter),
        "tar" => extract_tar(src, dest, extract_dir, None, emitter),
        "gz" => extract_tar(src, dest, extract_dir, Some(Compression::Gzip), emitter),
        "bz2" => extract_tar(src, dest, extract_dir, Some(Compression::Bzip2), emitter),
        "xz" => extract_tar(src, dest, extract_dir, Some(Compression::Xz), emitter),
        "zst" => extract_tar(src, dest, extract_dir, Some(Compression::Zstd), emitter),
        "rar" => extract_rar(src, dest, extract_dir, emitter),
        "msi" => extract_msi(src, dest, extract_dir, &[], emitter),
        "lzh" | "iso" => extract_with_7z_exe(src, dest, emitter),
        _ => Err(Error::ExtractionFailed(format!(
            "unsupported format: {}",
            fmt
        ))),
    }
}

/// The extractor a `[[HOK_EXTRACT]]` marker's `format` field selects.
///
/// A marker records *which* Scoop `Expand-*Archive` function the package
/// script called, so its declared `format` — not the source's name — must
/// decide the extractor. Official behaves the same way: `Expand-7zipArchive`
/// hands `$Path` straight to `7z.exe` (`lib/decompress.ps1:94`),
/// `Expand-InnoArchive` to `innounp.exe` (`:245`) and `Expand-MsiArchive` to
/// lessmsi (`:193`); none derives a format from the download's name. Renamed
/// downloads (`#/dl.7z_`, `#/dl.zip_`) and suffix-less archives therefore
/// still extract here even though [`detect_format`] cannot name them.
///
/// * `7z` — the 7-Zip family (`Expand-7zipArchive`). A source name
///   [`detect_format`] recognises keeps hok's in-process decoder (the fast
///   path, and exactly what the downloaded-archive path would pick); anything
///   else goes to [`extract_pseudo_7z`], which sniffs the *content* (plain 7z,
///   7z/zip SFX, NSIS, Inno) and finally falls back to `7z.exe`. A name is
///   never used to reject the source.
/// * `innosetup` / `msi` — `Expand-InnoArchive` / `Expand-MsiArchive`.
/// * a [`detect_format`] name — that decoder (`zip`, `tar`, …).
/// * anything else — official `Expand-7zipArchive` semantics via `7z.exe`.
///   An unrecognised `format` is never a silent no-op: the source is either
///   extracted or the error is reported; it is never copied as a plain file.
pub fn extract_by_marker_format(
    format: &str,
    src: &Path,
    dest: &Path,
    extract_dir: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    crate::internal::fs::ensure_dir(dest)?;
    match format {
        "innosetup" => extract_innosetup_or_fallback(src, dest, extract_dir, emitter),
        "msi" => extract_msi(src, dest, extract_dir, &[], emitter),
        "7z" => {
            let filename = src.file_name().unwrap_or_default().to_string_lossy();
            match detect_format(&filename) {
                Some(native) => extract_by_format(native, src, dest, extract_dir, emitter),
                None => extract_pseudo_7z(src, dest, extract_dir, emitter),
            }
        }
        other if is_native_format(other) => {
            extract_by_format(other, src, dest, extract_dir, emitter)
        }
        other => {
            tracing::debug!(
                "marker format '{}' is not a format hok decodes; falling back to 7z.exe",
                other
            );
            extract_7z_cli(
                src,
                dest,
                extract_dir,
                &ScriptCliOptions::default(),
                emitter,
            )
        }
    }
}

/// True when `format` is a name [`detect_format`] can return, i.e. a container
/// hok decodes in-process. Kept in step with [`extract_by_format`] by
/// `test_native_format_predicate_matches_dispatch`.
fn is_native_format(format: &str) -> bool {
    matches!(
        format,
        "7z" | "zip" | "tar" | "gz" | "bz2" | "xz" | "zst" | "rar" | "lzh" | "iso" | "msi"
    )
}

// ─── Compression enum for tar filters ────────────────────────────────

enum Compression {
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

// ─── 7z extraction via sevenz-rust2 ──────────────────────────────────

/// Installer signatures that embed standard 7z payloads. Both markers live
/// in the PE stub (the file head), so a bounded search is sufficient.
const NSIS_MARKER: &[u8] = b"Nullsoft Install System";
const INNO_MARKER: &[u8] = b"Inno Setup";
const INSTALLER_SIGNATURE_SCAN_LIMIT: usize = 1024 * 1024; // 1 MiB

/// NSIS overlay FirstHeader magic (`flags + 0xDEADBEEF + "NullsoftInst"`).
///
/// Present in *every* NSIS installer, unlike the stub version string
/// `Nullsoft Install System` which stripped/custom stubs (e.g. AltSnap)
/// omit. 7-Zip identifies NSIS by this same signature.
const NSIS_FIRST_HEADER_MAGIC: &[u8] = b"NullsoftInst";

/// Installer signature detected in the file head.
///
/// A single-pass classification: all markers live in the first 1 MiB of a PE
/// stub, so one bounded scan answers "is this an NSIS / Inno Setup installer,
/// and which one?" — used by both the SFX probe (which must *exclude*
/// installers) and the dispatch in [`extract_pseudo_7z`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstallerKind {
    /// Not a recognised NSIS / Inno Setup installer.
    None,
    Nsis,
    Inno,
}

/// Classify the installer format from the file head.
///
/// `NSIS_MARKER` / `NSIS_FIRST_HEADER_MAGIC` and `INNO_MARKER` are matched
/// over the first `INSTALLER_SIGNATURE_SCAN_LIMIT` bytes in one pass (the
/// Windows substring search is cheap; avoiding three separate 1 MiB scans
/// matters less than clarity, but one classifier keeps the three consumers
/// consistent by construction).
fn classify_installer(data: &[u8]) -> InstallerKind {
    let head = &data[..data.len().min(INSTALLER_SIGNATURE_SCAN_LIMIT)];
    if head.windows(NSIS_MARKER.len()).any(|w| w == NSIS_MARKER)
        || head
            .windows(NSIS_FIRST_HEADER_MAGIC.len())
            .any(|w| w == NSIS_FIRST_HEADER_MAGIC)
    {
        InstallerKind::Nsis
    } else if head.windows(INNO_MARKER.len()).any(|w| w == INNO_MARKER) {
        InstallerKind::Inno
    } else {
        InstallerKind::None
    }
}

/// Own the filter slice so it can be shared across worker threads.
fn owned_filter(filter: Option<&[&str]>) -> Option<Vec<String>> {
    filter.map(|f| f.iter().map(|s| s.to_string()).collect())
}

/// Extract a `.7z`-named cache file whose real content is unknown up front —
/// hence "pseudo-7z". Dispatches by sniffing the actual bytes: plain 7z,
/// 7z SFX / zip SFX (PE stub prefix), NSIS / Inno Setup installers, or a
/// fallback to external 7z.exe.
fn extract_pseudo_7z(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    // Read the whole file into memory once: block-parallel decoding shares
    // this buffer across worker threads. A plain 7z archive starts at
    // offset 0; the git package is a 7z SFX whose archive follows the PE
    // stub. Shared via Arc so the zip-SFX branch can hand it to workers
    // without moving it (a failed zip parse still falls through to the
    // 7z.exe fallback below).
    let file_data =
        Arc::new(std::fs::read(src).map_err(|e| {
            Error::ExtractionFailed(format!("cannot read {}: {}", src.display(), e))
        })?);

    const MAGIC_7Z: &[u8] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

    // Plain 7z archive.
    if file_data.starts_with(MAGIC_7Z) {
        return extract_7z_entries_mt(
            file_data,
            0,
            dest.to_path_buf(),
            owned_filter(filter),
            emitter.clone(),
        );
    }

    // Classify the file once (single 1 MiB head scan) and dispatch:
    // - None: any non-installer pseudo-7z may carry a 7z payload behind a PE
    //   stub (7z SFX) or a ZIP payload (behind a PE stub, e.g. Doubao, or as
    //   a plain zip misnamed .7z — the EOCD locator works for both, a
    //   prefix-less zip yields start 0). NSIS/Inno installers never take
    //   this path: they legitimately embed standard 7z payloads
    //   (`$PLUGINSDIR\app-64.7z` in electron-builder, `{tmp}` blobs in
    //   Inno) and must keep their installer structure — 7-Zip preserves it.
    // - Nsis/Inno: extract the installer structure with the pure-Rust nsis /
    //   innospect crates. The manifest's `innosetup: true` flag is the
    //   primary Inno route (exe files); this signature branch is the
    //   fallback for a `.7z`-named file whose content is actually an
    //   installer.
    // On any failure fall through to 7z.exe — never a hard error.
    match classify_installer(&file_data) {
        InstallerKind::None => {
            // PE-prefixed 7z SFX: search for embedded 7z data. The magic
            // search is bounded to PE files (a 7z SFX stub is always MZ);
            // the zip probe below has no such constraint.
            if file_data.starts_with(b"MZ")
                && let Some(pos) = file_data
                    .windows(MAGIC_7Z.len())
                    .position(|w| w == MAGIC_7Z)
            {
                // Validate the candidate before committing to the Rust
                // path, so a false magic match falls through to 7z.exe.
                let mut probe = std::io::Cursor::new(&file_data[pos..]);
                if sevenz_rust2::Archive::read(&mut probe, &sevenz_rust2::Password::empty()).is_ok()
                {
                    return extract_7z_entries_mt(
                        file_data,
                        pos,
                        dest.to_path_buf(),
                        owned_filter(filter),
                        emitter.clone(),
                    );
                }
            }
            // ZIP SFX / plain-zip-misnamed-.7z: locate the EOCD, slice from
            // the zip start, extract with the zip crate.
            if let Some(zip_start) = find_embedded_zip_start(&file_data)
                && extract_zip_embedded(file_data, zip_start, dest, filter, emitter).is_ok()
            {
                return Ok(());
            }
        }
        InstallerKind::Nsis if extract_nsis(src, dest, filter, emitter).is_ok() => {
            return Ok(());
        }
        InstallerKind::Inno if extract_innosetup(src, dest, filter, emitter).is_ok() => {
            return Ok(());
        }
        _ => {}
    }

    // Fall back to external 7z.exe which handles 7z SFX, Inno, NSIS, etc.
    extract_with_7z_exe(src, dest, emitter)
}

/// Extract a 7z archive from `data[start..]`, decoding solid blocks in
/// parallel (one worker per block, up to the CPU count).
///
/// Single-pass decoding per block via `BlockDecoder::for_each_entries` (the
/// naive per-file `read_file` re-decodes all data before the target file on
/// every call — catastrophic for solid archives like git: 56 MB, 6 solid
/// LZMA blocks, ~9.5k files). Decoding dominates (~42 s of ~61 s
/// single-threaded); block parallelism brings total extraction to ~30 s,
/// close to 7z.exe's ~29 s.
fn extract_7z_entries_mt(
    data: Arc<Vec<u8>>,
    start: usize,
    dest: PathBuf,
    filter: Option<Vec<String>>,
    emitter: Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    use sevenz_rust2::{Archive, BlockDecoder, Password};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let mut cursor = std::io::Cursor::new(&data[start..]);
    let archive = Archive::read(&mut cursor, &Password::empty())
        .map_err(|e| Error::ExtractionFailed(format!("7z parse error: {}", e)))?;
    let archive = Arc::new(archive);
    let password = Arc::new(Password::empty());
    let filter = Arc::new(filter);

    let total = archive
        .files
        .iter()
        .filter(|e: &&sevenz_rust2::ArchiveEntry| {
            !e.is_directory()
                && match filter.as_ref().as_ref() {
                    Some(f) => f.iter().any(|d| e.name().starts_with(d)),
                    None => true,
                }
        })
        .count();

    let block_count = archive.blocks.len();
    let workers = block_count
        .min(
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
        )
        .max(1);
    let next_block = Arc::new(AtomicUsize::new(0));
    let file_idx = Arc::new(AtomicUsize::new(0));
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let data = data.clone();
            let archive = archive.clone();
            let password = password.clone();
            let filter = filter.clone();
            let next_block = next_block.clone();
            let file_idx = file_idx.clone();
            let errors = errors.clone();
            let emitter = emitter.clone();
            let dest = dest.clone();
            std::thread::spawn(move || {
                // Borrowed filter view for strip_dir; the String storage
                // lives in the Arc shared by this worker, so the borrows are
                // valid for the whole loop.
                let filter_ref: Option<Vec<&str>> = filter
                    .as_ref()
                    .as_ref()
                    .map(|f| f.iter().map(|s| s.as_str()).collect());
                loop {
                    let block_index = next_block.fetch_add(1, Ordering::Relaxed);
                    if block_index >= archive.blocks.len() {
                        break;
                    }
                    let mut source = std::io::Cursor::new(&data[start..]);
                    let decoder =
                        BlockDecoder::new(1, block_index, &archive, &password, &mut source);
                    let result = decoder.for_each_entries(&mut |entry, reader| {
                        if entry.is_directory() {
                            return Ok(true);
                        }
                        let name = entry.name();
                        if let Some(f) = filter.as_deref()
                            && !f.iter().any(|d| name.starts_with(d))
                        {
                            return Ok(true);
                        }
                        let n = file_idx.fetch_add(1, Ordering::Relaxed);
                        emit_extract_progress(&emitter, n, Some(total));
                        let target = strip_dir(name, filter_ref.as_deref())
                            .unwrap_or_else(|| name.to_string());
                        if Path::new(&target)
                            .components()
                            .any(|c| c == Component::ParentDir)
                        {
                            return Err(sevenz_rust2::Error::Other(
                                format!("path traversal: {}", target).into(),
                            ));
                        }
                        let target_path = dest.join(&target);
                        if let Some(parent) = target_path.parent() {
                            crate::internal::fs::ensure_dir(parent)
                                .map_err(|e| sevenz_rust2::Error::Other(e.to_string().into()))?;
                        }
                        let mut buf = Vec::new();
                        reader
                            .read_to_end(&mut buf)
                            .map_err(|e| sevenz_rust2::Error::Other(e.to_string().into()))?;
                        std::fs::write(&target_path, &buf)
                            .map_err(|e| sevenz_rust2::Error::Other(e.to_string().into()))?;
                        Ok(true)
                    });
                    if let Err(e) = result {
                        errors.lock().unwrap().push(e.to_string());
                        break;
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle
            .join()
            .map_err(|_| Error::ExtractionFailed("7z extract worker panicked".into()))?;
    }
    if let Some(e) = errors.lock().unwrap().first() {
        return Err(Error::ExtractionFailed(format!("7z extract error: {}", e)));
    }

    // ── Stream-less entries ──────────────────────────────────────────────
    // Empty files and *every* directory entry carry no stream, so they belong
    // to no block and the per-block decoders above — which only walk block
    // payloads — never visit them. `ArchiveReader::for_each_entries` appends
    // an explicit pass for them (sevenz-rust2 `reader.rs`, "decode empty
    // files"); this hand-rolled block-parallel path bypasses it, which is why
    // empty files were silently dropped and empty directories never created.
    // Materialize them here, after the workers joined, so the extracted tree
    // matches what `7z.exe` produces.
    let filter_ref: Option<Vec<&str>> = filter
        .as_ref()
        .as_ref()
        .map(|f| f.iter().map(|s| s.as_str()).collect());
    for entry in archive.files.iter() {
        if entry.has_stream() {
            continue;
        }
        let name = entry.name();
        if name.is_empty() {
            continue;
        }
        if let Some(f) = filter_ref.as_deref()
            && !f.iter().any(|d| name.starts_with(d))
        {
            continue;
        }
        let target = strip_dir(name, filter_ref.as_deref()).unwrap_or_else(|| name.to_string());
        let target = target.trim_end_matches(['/', '\\']);
        if target.is_empty() {
            continue;
        }
        if Path::new(target)
            .components()
            .any(|c| c == Component::ParentDir)
        {
            return Err(Error::PathTraversalDetected(format!("7z: {}", target)));
        }
        let target_path = dest.join(target);
        if entry.is_directory() {
            // Explicit directory entries include *empty* directories, which
            // 7z.exe creates; nothing else in this path would bring them back.
            crate::internal::fs::ensure_dir(&target_path)?;
        } else {
            let n = file_idx.fetch_add(1, Ordering::Relaxed);
            emit_extract_progress(&emitter, n, Some(total));
            if let Some(parent) = target_path.parent() {
                crate::internal::fs::ensure_dir(parent)?;
            }
            std::fs::write(&target_path, []).map_err(|e| {
                Error::ExtractionFailed(format!("cannot write {}: {}", target_path.display(), e))
            })?;
        }
    }
    Ok(())
}

// ─── Zip extraction via zip crate ────────────────────────────────────

/// Combination of `Read + Seek` usable as a single trait object bound
/// (`dyn Read + Seek` is illegal — only one non-auto trait may be the
/// object's principal trait). Blanket-implemented for every reader.
trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// Where a zip archive's bytes come from for parallel extraction. Each worker
/// builds its own `ZipArchive` from this source (the zip crate's `ZipArchive`
/// is not `Sync`), so a file source is reopened per worker and a memory
/// source is a shared slice each worker wraps in its own `Cursor`.
enum ZipSource {
    /// A plain `.zip` file on disk.
    File(PathBuf),
    /// A zip payload embedded at `start` inside `data` (PE/SFX stub prefix).
    Memory { data: Arc<Vec<u8>>, start: usize },
}

impl ZipSource {
    fn open_archive(&self) -> Fallible<zip::ZipArchive<Box<dyn ReadSeek + '_>>> {
        use std::io::Cursor;
        match self {
            ZipSource::File(path) => {
                let file = std::fs::File::open(path)?;
                let reader: Box<dyn ReadSeek> = Box::new(file);
                let archive = zip::ZipArchive::new(reader).map_err(|e| {
                    Error::ExtractionFailed(format!("zip error for {}: {}", path.display(), e))
                })?;
                Ok(archive)
            }
            ZipSource::Memory { data, start } => {
                let payload = data.get(*start..).ok_or_else(|| {
                    Error::ExtractionFailed(format!("embedded zip start {} out of bounds", start))
                })?;
                let reader: Box<dyn ReadSeek> = Box::new(Cursor::new(payload));
                let archive = zip::ZipArchive::new(reader).map_err(|e| {
                    Error::ExtractionFailed(format!("embedded zip parse error: {}", e))
                })?;
                Ok(archive)
            }
        }
    }

    /// Number of entries in the archive (probed once before spawning workers).
    fn len(&self) -> Fallible<usize> {
        Ok(self.open_archive()?.len())
    }

    /// Entry indices ordered by compressed size, largest first. Workers claim
    /// indices in this order so the few huge entries (e.g. Doubao.dll at 304 MB
    /// compressed in a 614 MB SFX) are started first — otherwise a worker can
    /// get stuck on one big file while the others idle on small ones.
    fn entry_order(&self) -> Fallible<Vec<usize>> {
        let mut archive = self.open_archive()?;
        let mut order: Vec<(usize, u64)> = Vec::with_capacity(archive.len());
        for i in 0..archive.len() {
            let size = archive
                .by_index(i)
                .map(|e| e.compressed_size())
                .unwrap_or(0);
            order.push((i, size));
        }
        order.sort_by_key(|b| std::cmp::Reverse(b.1));
        Ok(order.into_iter().map(|(i, _)| i).collect())
    }
}

fn extract_zip(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let source = Arc::new(ZipSource::File(src.to_path_buf()));
    let total = source.len()?;
    extract_zip_mt(
        source,
        total,
        dest.to_path_buf(),
        owned_filter(filter),
        emitter.clone(),
    )
}

/// Parallel zip extraction core: each worker owns a `ZipArchive` instance
/// (built from `source` — `ZipArchive` is not `Sync`, so it cannot be
/// shared), and entries are claimed dynamically via an atomic counter. ZIP
/// entries carry their own local headers, so unlike solid 7z there is no
/// decode dependency between them — pure per-entry parallelism.
///
/// Progress/filter/path-traversal semantics match the single-threaded
/// version; failures are collected and reported after all workers join.
fn extract_zip_mt(
    source: Arc<ZipSource>,
    total: usize,
    dest: PathBuf,
    filter: Option<Vec<String>>,
    emitter: Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // Largest-first claim order: huge entries start on the first workers
    // instead of leaving them idle while small files finish.
    let order = Arc::new(source.entry_order()?);
    let workers = total
        .min(
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
        )
        .max(1);
    let next = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let filter = Arc::new(filter);

    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let source = source.clone();
            let order = order.clone();
            let next = next.clone();
            let done = done.clone();
            let errors = errors.clone();
            let filter = filter.clone();
            let emitter = emitter.clone();
            let dest = dest.clone();
            std::thread::spawn(move || {
                let filter_ref: Option<Vec<&str>> = filter
                    .as_ref()
                    .as_ref()
                    .map(|f| f.iter().map(|s| s.as_str()).collect());
                let mut archive = match source.open_archive() {
                    Ok(a) => a,
                    Err(e) => {
                        errors.lock().unwrap().push(e.to_string());
                        return;
                    }
                };
                // Cache directories created by this worker so repeat
                // `create_dir_all` calls for the same parent are skipped.
                let mut made_dirs: std::collections::HashSet<PathBuf> =
                    std::collections::HashSet::new();
                loop {
                    let slot = next.fetch_add(1, Ordering::Relaxed);
                    if slot >= order.len() {
                        break;
                    }
                    let i = order[slot];
                    let mut entry = match archive.by_index(i) {
                        Ok(e) => e,
                        Err(e) => {
                            errors.lock().unwrap().push(format!("zip entry {i}: {e}"));
                            break;
                        }
                    };
                    // Windows-created zips (e.g. croc's release) sometimes
                    // use backslash separators; normalize to `/` so directory
                    // detection (`ends_with('/')`), strip_dir and path-join all
                    // see consistent separators. Writing an entry that still
                    // ends in `\` would fail on Windows (path treated as a
                    // directory).
                    let name = entry.name().replace('\\', "/");
                    if name.ends_with('/') {
                        continue;
                    }
                    if let Some(f) = filter_ref.as_deref()
                        && !f.iter().any(|d| name.starts_with(d))
                    {
                        continue;
                    }
                    let n = done.fetch_add(1, Ordering::Relaxed);
                    emit_extract_progress(&emitter, n, Some(total));
                    let target = strip_dir(&name, filter_ref.as_deref()).unwrap_or(name);
                    if Path::new(&target)
                        .components()
                        .any(|c| c == Component::ParentDir)
                    {
                        errors
                            .lock()
                            .unwrap()
                            .push(format!("path traversal: {}", target));
                        break;
                    }
                    let target_path = dest.join(&target);
                    if let Some(parent) = target_path.parent()
                        && made_dirs.insert(parent.to_path_buf())
                        && let Err(e) = crate::internal::fs::ensure_dir(parent)
                    {
                        errors.lock().unwrap().push(e.to_string());
                        break;
                    }
                    let mut data = Vec::new();
                    if let Err(e) = entry.read_to_end(&mut data) {
                        errors
                            .lock()
                            .unwrap()
                            .push(format!("zip read {target}: {e}"));
                        break;
                    }
                    if let Err(e) = std::fs::write(&target_path, &data) {
                        errors.lock().unwrap().push(format!(
                            "cannot write {}: {}",
                            target_path.display(),
                            e
                        ));
                        break;
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle
            .join()
            .map_err(|_| Error::ExtractionFailed("zip extract worker panicked".into()))?;
    }

    let errs = errors.lock().unwrap();
    if !errs.is_empty() {
        return Err(Error::ExtractionFailed(format!(
            "zip extraction failed: {}",
            errs.join("; ")
        )));
    }
    Ok(())
}

/// Locate a ZIP archive embedded inside a PE/SFX file (e.g. an installer
/// stub that prepends executable code to a zip payload) by walking back from
/// the end-of-central-directory record.
///
/// Returns the byte offset of the zip payload (where the central directory's
/// relative offsets start) so callers can slice `data[start..]` and feed it to
/// [`zip::ZipArchive`] directly. `None` when no EOCD is found or the computed
/// start is inconsistent (out of bounds / not preceding the EOCD).
///
/// The EOCD's `cd_offset` is relative to the *zip payload start*, not the PE
/// file start, so the slice must begin there or every central-directory /
/// local-header offset would be wrong.
///
/// Layout: `[payload][central directory (cd_size)][EOCD record (22+comment)]`.
/// The EOCD record (comment included) sits entirely *after* the central
/// directory, so the CD starts at `eocd_pos - cd_size` — the comment length
/// does not shift it (unlike a naive `eocd - comment - cd_size`). This
/// mirrors rc-zip's `global_offset` derivation.
fn find_embedded_zip_start(data: &[u8]) -> Option<usize> {
    const EOCD_SIG: &[u8] = b"PK\x05\x06";
    const EOCD_LEN: usize = 22;
    const MAX_COMMENT: usize = 0xFFFF;

    // EOCD sits within the last 64 KiB + comment of the file.
    let tail_start = data.len().saturating_sub(MAX_COMMENT + EOCD_LEN);
    let tail = data.get(tail_start..)?;
    let eocd_rel = tail
        .windows(EOCD_LEN)
        .rposition(|w| w.starts_with(EOCD_SIG))?;
    let eocd = tail_start + eocd_rel;

    let u16_at = |o: usize| -> Option<u16> {
        data.get(eocd + o..eocd + o + 2)?
            .try_into()
            .ok()
            .map(u16::from_le_bytes)
    };
    let u32_at = |o: usize| -> Option<u32> {
        data.get(eocd + o..eocd + o + 4)?
            .try_into()
            .ok()
            .map(u32::from_le_bytes)
    };

    let records = u16_at(10)?;
    let cd_size = u32_at(12)?;
    let cd_offset = u32_at(16)?;

    // ZIP64: sentinel values in the EOCD mean the real 64-bit numbers live in
    // the zip64 EOCD record (PK\x06\x06), found via the locator (PK\x06\x07)
    // which sits directly before the EOCD record.
    let (cd_size, cd_offset, cd_end) =
        if records == 0xFFFF || cd_size == u32::MAX || cd_offset == u32::MAX {
            const LOCATOR_SIG: &[u8] = b"PK\x06\x07";
            const LOCATOR_LEN: usize = 20;
            const Z64_SIG: &[u8] = b"PK\x06\x06";
            let locator = data.get(eocd.checked_sub(LOCATOR_LEN)?..eocd)?;
            if !locator.starts_with(LOCATOR_SIG) {
                return None;
            }
            let z64_offset = u64::from_le_bytes(locator.get(8..16)?.try_into().ok()?) as usize;
            let z64 = data.get(z64_offset..)?;
            if !z64.starts_with(Z64_SIG) {
                return None;
            }
            // zip64 EOCD record: ... records(8) @24, cd_size(8) @40, cd_offset(8) @48.
            // The central directory ends where the zip64 EOCD record begins.
            let cd_size = u64::from_le_bytes(z64.get(40..48)?.try_into().ok()?) as usize;
            let cd_offset = u64::from_le_bytes(z64.get(48..56)?.try_into().ok()?) as usize;
            (cd_size, cd_offset, z64_offset)
        } else {
            (cd_size as usize, cd_offset as usize, eocd)
        };

    // The central directory ends where the EOCD (or zip64 EOCD) record
    // begins; comment bytes are inside that record, not between CD and EOCD.
    let cd_start = cd_end.checked_sub(cd_size)?;
    if cd_start >= cd_end {
        return None;
    }
    let zip_start = cd_start.checked_sub(cd_offset)?;
    Some(zip_start)
}

/// Extract a ZIP archive embedded at `start` inside `data` (PE/SFX stub
/// prefix), with progress + filter semantics matching [`extract_zip`].
/// Parallel: each worker slices its own `Cursor` over the shared payload.
fn extract_zip_embedded(
    data: Arc<Vec<u8>>,
    start: usize,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let source = Arc::new(ZipSource::Memory { data, start });
    let total = source.len()?;
    extract_zip_mt(
        source,
        total,
        dest.to_path_buf(),
        owned_filter(filter),
        emitter.clone(),
    )
}

// ─── Tar extraction via tar crate ────────────────────────────────────

fn extract_tar(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    compression: Option<Compression>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    use tar::Archive as TarArchive;

    let file = std::fs::File::open(src)?;
    let reader: Box<dyn Read + Send> = match compression {
        Some(Compression::Gzip) => Box::new(flate2::read::GzDecoder::new(file)),
        Some(Compression::Bzip2) => Box::new(bzip2::read::BzDecoder::new(file)),
        // lzma-rust2 (the same optimized decoder sevenz-rust2 uses) is ~1.5x
        // faster than lzma-rs 0.3 and streams instead of buffering the whole
        // decompressed archive in memory.
        Some(Compression::Xz) => Box::new(lzma_rust2::XzReader::new(file, false)),
        Some(Compression::Zstd) => Box::new(zstd::Decoder::new(file)?),
        None => Box::new(file),
    };

    if filter.is_some() {
        let mut archive = TarArchive::new(reader);
        let entries = archive.entries()?;
        for (i, entry) in entries.enumerate() {
            let mut entry = entry?;
            let path = entry.path()?.to_string_lossy().to_string();
            if let Some(f) = filter
                && !f.iter().any(|d| path.starts_with(d))
            {
                continue;
            }
            emit_extract_progress(emitter, i, None);
            let target = strip_dir(&path, filter).unwrap_or(path);
            if Path::new(&target)
                .components()
                .any(|c| c == Component::ParentDir)
            {
                return Err(Error::PathTraversalDetected(format!("tar: {}", target)));
            }
            let target_path = dest.join(&target);
            if entry.header().entry_type().is_dir() {
                crate::internal::fs::ensure_dir(&target_path)?;
                continue;
            }
            if let Some(parent) = target_path.parent() {
                crate::internal::fs::ensure_dir(parent)?;
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            std::fs::write(&target_path, &data)?;
        }
    } else {
        let mut archive = TarArchive::new(reader);
        archive.unpack(dest)?;
    }
    Ok(())
}

// ─── RAR extraction via the pure-Rust rars crate ─────────────────────

/// Every file of the volume set `src` belongs to, in archive order.
///
/// Only the names are derived here — a candidate is added only when it exists —
/// so the caller can read each one and let a genuine read error surface.
///
/// Three shapes are recognised, matching what encoders emit:
///
/// * `X.partN.rar` — the new naming. A later volume is walked back to the
///   first, so being handed `X.part3.rar` still yields the whole set.
/// * `X.rar` — the old naming, with `X.r00`, `X.r01`, … following it.
/// * `X.rNN` — a later old-named volume; the set is rebuilt from `X.rar`.
///
/// Anything else is a single-file archive.
fn rar_volume_paths(src: &Path) -> Vec<PathBuf> {
    let single = || vec![src.to_path_buf()];
    let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return single();
    };
    let lower = name.to_ascii_lowercase();

    // Bound every walk: a corrupt or hostile directory must not spin.
    const MAX_VOLUMES: u64 = 10_000;

    // `X.partN.rar`
    if let Some(at) = lower.rfind(".part") {
        let digits = &name[at + 5..];
        let index = digits
            .strip_suffix(".rar")
            .filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()));
        if let Some(index) = index {
            let stem = &name[..at];
            let width = index.len();
            let mut first: u64 = index.parse().unwrap_or(1);
            while first > 1 {
                let previous = first - 1;
                let candidate = src.with_file_name(format!("{stem}.part{previous:0width$}.rar"));
                if !candidate.is_file() {
                    break;
                }
                first = previous;
            }
            let mut out = Vec::new();
            let mut n = first;
            while out.len() < MAX_VOLUMES as usize {
                let candidate = src.with_file_name(format!("{stem}.part{n:0width$}.rar"));
                if !candidate.is_file() {
                    break;
                }
                out.push(candidate);
                n += 1;
            }
            return if out.is_empty() { single() } else { out };
        }
    }

    // `X.rar` / `X.rNN`
    let stem = name
        .strip_suffix(".rar")
        .or_else(|| name.strip_suffix(".RAR"))
        .map(str::to_string)
        .or_else(|| {
            let (stem, extension) = name.rsplit_once('.')?;
            let is_old_volume = extension.len() == 3
                && extension[..1].eq_ignore_ascii_case("r")
                && extension[1..].chars().all(|c| c.is_ascii_digit());
            is_old_volume.then(|| stem.to_string())
        });
    let Some(stem) = stem else {
        return single();
    };

    let mut out = Vec::new();
    // Start from the first volume when it is present, even if the caller handed
    // us a later one.
    let first_volume = src.with_file_name(format!("{stem}.rar"));
    if first_volume.is_file() {
        out.push(first_volume);
    }
    let mut index = 0u64;
    while out.len() < MAX_VOLUMES as usize {
        let candidate = src.with_file_name(format!("{stem}.r{index:02}"));
        if !candidate.is_file() {
            break;
        }
        out.push(candidate);
        index += 1;
    }
    if out.is_empty() { single() } else { out }
}

/// Read `src` and every volume that belongs to it.
fn open_rar_volumes(src: &Path) -> Fallible<Vec<rars::Archive>> {
    let mut volumes = Vec::new();
    for path in rar_volume_paths(src) {
        match rars::ArchiveReader::read_path(&path) {
            Ok(archive) => volumes.push(archive),
            // The first volume failing is the archive failing. A later volume
            // failing means the set is incomplete: stop there and let
            // extraction report the missing continuation.
            Err(e) if volumes.is_empty() => {
                return Err(Error::ExtractionFailed(format!("cannot open rar: {}", e)));
            }
            Err(_) => break,
        }
    }
    if volumes.is_empty() {
        return Err(Error::ExtractionFailed(
            "cannot open rar: no volumes".into(),
        ));
    }
    Ok(volumes)
}

fn extract_rar(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    use std::io::Write;

    let volumes = open_rar_volumes(src)?;
    let members = rars::volume_members(&volumes)
        .map_err(|e| Error::ExtractionFailed(format!("rar read entries: {}", e)))?;

    // Refuse a traversal archive before writing anything. The previous backend
    // sanitised `..` to `_` inside its C++ decoder, so this guard never fired
    // for it; this decoder reports the stored name, so the guard is live now
    // and rejecting up front leaves no half-written destination behind.
    for member in &members {
        let name = member.meta.name_lossy();
        let target = strip_dir(&name, filter).unwrap_or(name);
        if Path::new(&target)
            .components()
            .any(|c| c == Component::ParentDir)
        {
            return Err(Error::PathTraversalDetected(format!("rar: {}", target)));
        }
    }

    let mut file_idx = 0usize;
    rars::extract_volumes_to(&volumes, None, |meta| {
        // The writer is only asked for once the entry is decoded, so an entry
        // excluded by `extract_dir` is drained into a sink rather than written.
        let sink = || Ok(Box::new(std::io::sink()) as Box<dyn Write>);

        let name = meta.name_lossy();
        if let Some(f) = filter
            && !f.iter().any(|d| name.starts_with(d))
        {
            return sink();
        }
        emit_extract_progress(emitter, file_idx, None);
        file_idx += 1;

        let target = strip_dir(&name, filter).unwrap_or(name);
        let target_path = dest.join(&target);

        if meta.is_directory {
            crate::internal::fs::ensure_dir(&target_path).map_err(rars::Error::from)?;
            return sink();
        }
        if let Some(parent) = target_path.parent() {
            crate::internal::fs::ensure_dir(parent).map_err(rars::Error::from)?;
        }
        let file = std::fs::File::create(&target_path)
            .map_err(|e| rars::Error::from(std::io::Error::other(e.to_string())))?;
        Ok(Box::new(file) as Box<dyn Write>)
    })
    .map_err(|e| Error::ExtractionFailed(format!("rar extract: {}", e)))?;

    Ok(())
}

// ─── External helper tools ───────────────────────────────────────────

/// Resolve a Scoop helper executable: the shim hok's own dependency install
/// creates (`<SCOOP>\shims\<name>.exe`) first, then bare `PATH` lookup.
///
/// The shim is what `manifest::Manifest::dependencies` provisions — it injects
/// `7zip` for any script mentioning `Expand-7zipArchive`, `innounp` for
/// `Expand-InnoArchive` and `lessmsi` for `Expand-MsiArchive` — so the helper
/// is present exactly when the script that needs it is.
fn helper_exe(name: &str) -> PathBuf {
    let path_env = std::env::var("SCOOP").unwrap_or_default();
    let shim = Path::new(&path_env)
        .join("shims")
        .join(format!("{name}.exe"));
    if shim.exists() {
        shim
    } else {
        PathBuf::from(format!("{name}.exe"))
    }
}

/// Build `-<prefix><path>` as a single `OsString`, so a non-UTF-8 path is not
/// mangled by a `display()` round-trip.
fn arg_with_path(prefix: &str, path: &Path) -> std::ffi::OsString {
    let mut arg = std::ffi::OsString::from(prefix);
    arg.push(path);
    arg
}

/// Run `7z.exe` with an explicit argument list, forwarding its `-bsp1`
/// progress to the event bus; a non-zero exit is an error.
fn run_7z_exe(
    exe: &Path,
    args: &[std::ffi::OsString],
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let mut child = Command::new(exe)
        .args(args)
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            Error::ExtractionFailed(format!(
                "failed to launch 7z.exe (install '7zip' via hok first): {}",
                e
            ))
        })?;

    // Parse progress from stderr. 7-Zip's `-bsp1` writes carriage-return
    // separated progress (`\r69% 6143`) WITHOUT newlines, so
    // `BufRead::lines()` would buffer the entire stream until the process
    // exits and never emit progress. Read up to each `\r` instead.
    if let Some(stderr) = child.stderr.take() {
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader
                .read_until(b'\r', &mut line)
                .map_err(|e| Error::ExtractionFailed(format!("read 7z progress: {}", e)))?;
            if n == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            if let Some(pct) = text
                .trim()
                .split('%')
                .next()
                .and_then(|s| s.parse::<u8>().ok())
                && let Some(tx) = emitter
            {
                let _ = tx.send(Event::PackageExtractProgress(format!("7z {}%", pct)));
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| Error::ExtractionFailed(format!("failed to wait for 7z.exe: {}", e)))?;

    if !status.success() {
        return Err(Error::ExtractionFailed(format!(
            "7z.exe exited with code {:?}",
            status.code()
        )));
    }
    Ok(())
}

/// Run an external helper to completion and fail on a non-zero exit, keeping
/// its stderr in the message (helpers such as `innounp.exe` report the real
/// reason there).
fn run_helper(exe: &Path, args: &[std::ffi::OsString], tool: &str) -> Fallible<()> {
    let output = Command::new(exe)
        .args(args)
        .output()
        .map_err(|e| Error::ExtractionFailed(format!("failed to launch {tool}: {}", e)))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::ExtractionFailed(format!(
            "{tool} exited with code {:?}: {}",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(())
}

// ─── `Expand-*Archive` CLI options from package scripts ───────────────

/// `-Overwrite` as declared by Scoop's `Expand-7zipArchive`
/// (`lib/decompress.ps1:77-79`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overwrite {
    /// `-Overwrite All` → 7-Zip `-aoa`.
    All,
    /// `-Overwrite Skip` → 7-Zip `-aos`.
    Skip,
    /// `-Overwrite Rename` → 7-Zip `-aou`.
    Rename,
}

impl Overwrite {
    /// Parse the lowercased `overwrite` marker field.
    pub fn from_marker(field: &str) -> Option<Self> {
        match field {
            "all" => Some(Self::All),
            "skip" => Some(Self::Skip),
            "rename" => Some(Self::Rename),
            _ => None,
        }
    }

    /// The 7-Zip switch official maps this value to
    /// (`lib/decompress.ps1:102-106`).
    fn as_7z_switch(self) -> &'static str {
        match self {
            Self::All => "-aoa",
            Self::Skip => "-aos",
            Self::Rename => "-aou",
        }
    }
}

/// The command-line options a package script handed to a Scoop
/// `Expand-*Archive` helper.
///
/// These are arguments of the *helper tools* (`7z.exe` / `innounp.exe` /
/// `lessmsi.exe`), not an abstract request: official passes `-Switches`
/// through `-split` verbatim (`lib/decompress.ps1:99-101`) and turns
/// `-Overwrite` into `-aoa`/`-aos`/`-aou` (`:102-106`). hok therefore applies
/// them by invoking the same tool rather than re-implementing its option
/// semantics natively — dropping them is not an option, because `-p`
/// (encrypted archives), `-x!`/`-xr!` (exclusions) and
/// `-Overwrite Skip|Rename` all change what lands on disk.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScriptCliOptions {
    /// `-Switches`, already whitespace-split (official's `-split $Switches`).
    pub switches: Vec<String>,
    /// `-Overwrite`, declared only by `Expand-7zipArchive`.
    pub overwrite: Option<Overwrite>,
}

impl ScriptCliOptions {
    /// True when the call used neither `-Switches` nor `-Overwrite`; such a
    /// marker keeps the native extractor, so calls that never passed these
    /// options are byte-for-byte unchanged.
    pub fn is_empty(&self) -> bool {
        self.switches.is_empty() && self.overwrite.is_none()
    }
}

/// Official `Expand-7zipArchive`'s `$IsTar` test (`lib/decompress.ps1:95`):
/// `((strip_ext $Path) -match '\.tar$') -or ($Path -match '\.t[abgpx]z2?$')`.
///
/// Note that a bare `.tar` is *not* `$IsTar` upstream — only a compressed tar
/// (`.tar.gz`) or a `.t[abgpx]z2?` name is.
fn is_tar_container(path: &Path) -> bool {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    // `strip_ext`: everything up to the last dot.
    let stem = match name.rfind('.') {
        Some(idx) => &name[..idx],
        None => name.as_str(),
    };
    stem.ends_with(".tar")
        || [".taz", ".tbz", ".tbz2", ".tgz", ".tpz", ".txz"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// Official Scoop's `Expand-7zipArchive` argument list
/// (`lib/decompress.ps1:94-106`), plus hok's own `-bso0 -bsp1` progress flags:
///
/// ```text
/// x <path> -o<dest> -xr!*.nsis -y [-ir!<extract_dir>\*] [switches] [-ao*]
/// ```
///
/// Pure so the parity with official can be asserted without running 7z.exe.
/// `switch -Regex` order in official puts the `-ir!` include filter before the
/// `-Switches`, and the `-ao*` overwrite switch after them.
fn seven_zip_cli_args(
    src: &Path,
    dest: &Path,
    extract_dir: Option<&str>,
    switches: &[String],
    overwrite: Option<Overwrite>,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        std::ffi::OsString::from("x"),
        src.as_os_str().to_os_string(),
        arg_with_path("-o", dest),
        // 7-Zip keeps `.nsis` side files out of the tree, like official.
        std::ffi::OsString::from("-xr!*.nsis"),
        std::ffi::OsString::from("-y"),
    ];
    // Official skips the include filter for tar containers: the first pass is
    // only meant to unwrap the outer container (`:95-98`).
    if !is_tar_container(src)
        && let Some(dir) = extract_dir
    {
        args.push(std::ffi::OsString::from(format!("-ir!{dir}\\*")));
    }
    args.extend(switches.iter().map(std::ffi::OsString::from));
    if let Some(overwrite) = overwrite {
        args.push(std::ffi::OsString::from(overwrite.as_7z_switch()));
    }
    args.push(std::ffi::OsString::from("-bso0"));
    args.push(std::ffi::OsString::from("-bsp1"));
    args
}

/// Official Scoop's `Expand-InnoArchive` argument list
/// (`lib/decompress.ps1:245-253`):
///
/// ```text
/// -x -d<dest> <path> -y [-c{app}\<extract_dir> | -c<extract_dir> | -c{app}] [switches]
/// ```
///
/// The `-c` component mirrors official's `switch -Regex ($ExtractDir)`: a
/// non-`{`-prefixed value is anchored under `{app}`, an already-anchored value
/// is taken as-is, and an absent one selects the whole `{app}` tree.
fn innounp_cli_args(
    src: &Path,
    dest: &Path,
    extract_dir: Option<&str>,
    switches: &[String],
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        std::ffi::OsString::from("-x"),
        arg_with_path("-d", dest),
        src.as_os_str().to_os_string(),
        std::ffi::OsString::from("-y"),
    ];
    match extract_dir {
        Some(dir) if dir.starts_with('{') => args.push(format!("-c{dir}").into()),
        Some(dir) if !dir.is_empty() => args.push(format!("-c{{app}}\\{dir}").into()),
        _ => args.push(std::ffi::OsString::from("-c{app}")),
    }
    args.extend(switches.iter().map(std::ffi::OsString::from));
    args
}

/// Promote `dest/<extract_dir>` up into `dest`, mirroring official Scoop's
/// `movedir "$DestinationPath\$ExtractDir" $DestinationPath` plus the
/// empty-top-directory cleanup (`lib/decompress.ps1:122-129`).
///
/// Used by the 7z CLI path, where the include filter (`-ir!`) leaves the
/// subtree nested; the native path instead filters and strips in one pass.
fn promote_extract_dir(dest: &Path, extract_dir: &str) -> Fallible<()> {
    let from = dest.join(extract_dir);
    if from == dest || !from.exists() {
        return Ok(());
    }
    // Same volume, so `rename` moves whole subtrees atomically; an existing
    // destination entry is replaced first (robocopy's `/move` overwrites).
    for entry in std::fs::read_dir(&from)
        .map_err(|e| Error::ExtractionFailed(format!("read {}: {}", from.display(), e)))?
    {
        let entry = entry.map_err(|e| Error::ExtractionFailed(format!("read dir entry: {}", e)))?;
        let dst = dest.join(entry.file_name());
        let _ = std::fs::remove_file(&dst);
        let _ = crate::internal::fs::remove_dir(&dst);
        std::fs::rename(entry.path(), &dst).map_err(|e| {
            Error::ExtractionFailed(format!("move '{}': {}", entry.path().display(), e))
        })?;
    }
    // Drop the emptied subtree, then an emptied top component (`a/b` → `a`).
    let _ = std::fs::remove_dir(&from);
    if let Some(top) = extract_dir.split(['\\', '/']).next()
        && !top.is_empty()
    {
        let _ = std::fs::remove_dir(dest.join(top));
    }
    Ok(())
}

/// Extract via external `7z.exe` with a script's `-Switches`/`-Overwrite`.
///
/// Mirrors official `Expand-7zipArchive`: the outer pass unpacks the container,
/// and for a compressed tar it then unpacks the inner `.tar` — official's
/// recursive call deliberately drops `$Switches`/`$Overwrite`
/// (`lib/decompress.ps1:117`), so the inner pass is the plain native one.
fn extract_7z_cli(
    src: &Path,
    dest: &Path,
    extract_dir: Option<&[&str]>,
    cli: &ScriptCliOptions,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let single_extract_dir = extract_dir.and_then(|d| d.first().copied());
    let args = seven_zip_cli_args(src, dest, single_extract_dir, &cli.switches, cli.overwrite);
    run_7z_exe(&helper_exe("7z"), &args, emitter)?;

    if is_tar_container(src) {
        let inner = inner_tar(dest)?;
        let extract_dirs = extract_dir.map(|d| d.to_vec());
        let extract_refs = extract_dirs.as_deref();
        extract(&inner, dest, extract_refs, None, false, emitter)?;
        let _ = std::fs::remove_file(&inner);
        return Ok(());
    }
    if let Some(dir) = single_extract_dir {
        promote_extract_dir(dest, dir)?;
    }
    Ok(())
}

/// The single `.tar` the first pass of a compressed-tar extraction left in
/// `dest` — official finds it by regexing the `7z l` log
/// (`lib/decompress.ps1:113-117`); scanning the destination is equivalent for
/// the one-container case and does not depend on log formatting.
fn inner_tar(dest: &Path) -> Fallible<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dest)
        .map_err(|e| Error::ExtractionFailed(format!("read {}: {}", dest.display(), e)))?
    {
        let entry = entry.map_err(|e| Error::ExtractionFailed(format!("read dir entry: {}", e)))?;
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("tar"))
        {
            found.push(path);
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        n => Err(Error::ExtractionFailed(format!(
            "expected one inner .tar in {}, found {}",
            dest.display(),
            n
        ))),
    }
}

/// Extract an Inno Setup installer via `innounp.exe` with a script's
/// `-Switches` (official `Expand-InnoArchive`, `lib/decompress.ps1:244-254`).
fn extract_inno_cli(
    src: &Path,
    dest: &Path,
    extract_dir: Option<&[&str]>,
    cli: &ScriptCliOptions,
    _emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    if cli.overwrite.is_some() {
        // Structurally unreachable: only `Expand-7zipArchive` declares
        // `-Overwrite`, and the marker writer only emits the field from there.
        // Fail loudly rather than drop a declared option on the floor.
        return Err(Error::ExtractionFailed(
            "innounp has no -Overwrite semantics; refusing to ignore it".into(),
        ));
    }
    let args = innounp_cli_args(
        src,
        dest,
        extract_dir.and_then(|d| d.first().copied()),
        &cli.switches,
    );
    run_helper(&helper_exe("innounp"), &args, "innounp.exe")
}

/// Extract a marker that carried `Expand-*Archive` CLI options by handing them
/// to the tool that defines them: `7z.exe` for the 7z family, `innounp.exe`
/// for Inno Setup, `lessmsi.exe` for MSI. Dispatch is on the marker's declared
/// `format`, which is the extractor the package script asked for.
fn extract_with_cli(
    format: &str,
    src: &Path,
    dest: &Path,
    extract_dir: Option<&[&str]>,
    cli: &ScriptCliOptions,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    crate::internal::fs::ensure_dir(dest)?;
    match format {
        "innosetup" => extract_inno_cli(src, dest, extract_dir, cli, emitter),
        "msi" => {
            if cli.overwrite.is_some() {
                return Err(Error::ExtractionFailed(
                    "lessmsi has no -Overwrite semantics; refusing to ignore it".into(),
                ));
            }
            if !cli.switches.is_empty() {
                tracing::debug!("msi extract: forwarding -Switches to lessmsi");
            }
            extract_msi(src, dest, extract_dir, &cli.switches, emitter)
        }
        // `7z` — and any future format hok does not know — use Scoop's
        // `Expand-7zipArchive` semantics, whose options are 7-Zip's own.
        _ => extract_7z_cli(src, dest, extract_dir, cli, emitter),
    }
}

/// Fallback for formats only the external tool covers (`lzh`, `iso`).
fn extract_with_7z_exe(
    src: &Path,
    dest: &Path,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let args = vec![
        std::ffi::OsString::from("x"),
        src.as_os_str().to_os_string(),
        arg_with_path("-o", dest),
        std::ffi::OsString::from("-y"),
        std::ffi::OsString::from("-bso0"),
        std::ffi::OsString::from("-bsp1"),
    ];
    run_7z_exe(&helper_exe("7z"), &args, emitter)
}

// ─── MSI extraction via lessmsi ───────────────────────────────

/// Extract a Windows Installer (`.msi`) archive via the external `lessmsi`
/// utility, which hok installs as the `lessmsi` helper dependency whenever the
/// manifest URL ends in `.msi` (see `manifest::Manifest::dependencies`).
///
/// Mirrors official Scoop's `Expand-MsiArchive`. lessmsi extracts in place
/// into `dest` and always wraps the payload in a `SourceDir` folder, so the
/// manifest's `extract_dir` subtree (or `SourceDir` itself) is then moved up
/// into `dest` and the now-empty wrapper is removed. Extraction happens in
/// place — no temporary staging directory and no double copy.
///
/// The trailing separator on the target argument is what tells lessmsi to treat
/// it as an extraction directory rather than a filename filter.
fn extract_msi(
    src: &Path,
    dest: &Path,
    extract_dir: Option<&[&str]>,
    switches: &[String],
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    // Resolve lessmsi.exe from Scoop's shims or PATH, like `extract_with_7z_exe`.
    let exe = helper_exe("lessmsi");

    // The trailing separator signals an extraction directory to lessmsi.
    let target = format!("{}{}", dest.display(), std::path::MAIN_SEPARATOR);

    let mut command = Command::new(&exe);
    command.arg("x").arg(src).arg(&target);
    // Official appends its `-Switches` after the base argument list
    // (`lib/decompress.ps1:199-201`), which is where lessmsi's own options go.
    command.args(switches);
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            Error::ExtractionFailed(format!(
                "failed to launch lessmsi.exe (install 'lessmsi' via hok first): {}",
                e
            ))
        })?;

    // Parse `n/total filename` progress lines from stdout, like the 7z path.
    if let Some(stdout) = child.stdout.take() {
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| Error::ExtractionFailed(format!("read lessmsi progress: {}", e)))?;
            if n == 0 {
                break;
            }
            // lessmsi reports `n/total filename`, so compute a percentage.
            if let Some(part) = line.split_whitespace().next()
                && let Some((n, t)) = part.split_once('/')
                && let (Ok(n), Ok(t)) = (n.trim().parse::<f64>(), t.trim().parse::<f64>())
                && t > 0.0
                && let Some(tx) = emitter
            {
                let pct = (n / t * 100.0).round() as u8;
                let _ = tx.send(Event::PackageExtractProgress(format!("msi {}%", pct)));
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| Error::ExtractionFailed(format!("failed to wait for lessmsi.exe: {}", e)))?;
    if !status.success() {
        return Err(Error::ExtractionFailed(format!(
            "lessmsi.exe exited with code {:?}",
            status.code()
        )));
    }

    // Promote the extracted `SourceDir` payload into `dest`.
    promote_msi_content(dest, extract_dir)
}

/// Promote a lessmsi/msiexec `SourceDir` payload up into `dest`, mirroring
/// Scoop's `movedir` (`robocopy <from> <to> /e /move`).
///
/// lessmsi wraps the payload in `SourceDir`, so the manifest's `extract_dir`
/// subtree (`SourceDir/<extract_dir>`, falling back to `<extract_dir>` or
/// `SourceDir`) is promoted into `dest` and the now-empty `SourceDir` wrapper
/// is removed. Promotion happens in place — no temporary staging directory.
fn promote_msi_content(dest: &Path, extract_dir: Option<&[&str]>) -> Fallible<()> {
    let source_dir = dest.join("SourceDir");
    let mut content_root: PathBuf = if let Some(dirs) = extract_dir {
        match dirs.iter().find(|d| !d.is_empty()) {
            Some(dir) => {
                let in_source = source_dir.join(dir);
                if in_source.exists() {
                    in_source
                } else {
                    dest.join(dir)
                }
            }
            None => source_dir.clone(),
        }
    } else {
        source_dir.clone()
    };
    if !content_root.exists() && source_dir.exists() {
        content_root = source_dir.clone();
    }

    if content_root != dest && content_root.exists() {
        // Same volume, so a plain `rename` moves whole trees atomically.
        let entries = std::fs::read_dir(&content_root)
            .map_err(|e| Error::ExtractionFailed(format!("read msi source: {}", e)))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| Error::ExtractionFailed(format!("read msi entry: {}", e)))?;
            let dst = dest.join(entry.file_name());
            let _ = std::fs::remove_file(&dst);
            let _ = crate::internal::fs::remove_dir(&dst);
            std::fs::rename(entry.path(), dst).map_err(|e| {
                Error::ExtractionFailed(format!(
                    "move msi entry '{}': {}",
                    entry.path().display(),
                    e
                ))
            })?;
        }
    }

    // Remove the now-empty `SourceDir` wrapper (and any empty extract_dir dir).
    if source_dir.exists() {
        let _ = crate::internal::fs::remove_dir(&source_dir);
    }
    Ok(())
}

fn extract_innosetup(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let data = std::fs::read(src)
        .map_err(|e| Error::ExtractionFailed(format!("cannot read {}: {}", src.display(), e)))?;

    let installer = innospect::InnoInstaller::from_bytes(&data)
        .map_err(|e| Error::ExtractionFailed(format!("innospect parse error: {}", e)))?;

    for (i, result) in installer.extract_files().enumerate() {
        let (file_entry, bytes) = result
            .map_err(|e| Error::ExtractionFailed(format!("innospect extract error: {}", e)))?;

        // destination is the Inno Setup install path, e.g. `{app}\bin\file.exe`.
        // We strip `{app}\` prefix since the extraction root IS the app dir.
        let name = file_entry.destination.as_str();
        if name.is_empty() {
            continue;
        }
        // Strip Inno Setup constants from the destination path
        let name = strip_innopath(name);
        if name.is_empty() {
            continue;
        }
        if let Some(f) = filter
            && !f.iter().any(|d| name.starts_with(d))
        {
            continue;
        }
        emit_extract_progress(emitter, i, None);
        let target = strip_dir(name, filter).unwrap_or_else(|| name.to_string());
        if Path::new(&target)
            .components()
            .any(|c| c == Component::ParentDir)
        {
            return Err(Error::PathTraversalDetected(format!(
                "innosetup: {}",
                target
            )));
        }
        let target_path = dest.join(&target);
        if let Some(parent) = target_path.parent() {
            crate::internal::fs::ensure_dir(parent)?;
        }
        std::fs::write(&target_path, &bytes).map_err(|e| {
            Error::ExtractionFailed(format!("cannot write {}: {}", target_path.display(), e))
        })?;
    }
    Ok(())
}

/// Extract a manifest innosetup:true installer.
///
/// The pure-Rust innospect path is the primary route for genuine Inno Setup.
/// Some installers (notably electron-builder NSIS) are also flagged
/// innosetup:true, so if innospect rejects the file as not-Inno, fall back to
/// the installer classifier (extract_pseudo_7z) which handles NSIS via the
/// nsis crate, 7z SFX / zip SFX, and finally external 7z.exe.
fn extract_innosetup_or_fallback(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    // Sniff the bytes once to pick Inno vs fallback. Genuine Inno is then
    // extracted by extract_innosetup; a rejection falls through to the
    // classifier (both re-read the file — acceptable for installer files).
    let data = match std::fs::read(src) {
        Ok(d) => d,
        Err(e) => {
            return Err(Error::ExtractionFailed(format!(
                "cannot read {}: {}",
                src.display(),
                e
            )));
        }
    };
    if innospect::InnoInstaller::from_bytes(&data).is_ok() {
        extract_innosetup(src, dest, filter, emitter)
    } else {
        extract_pseudo_7z(src, dest, filter, emitter)
    }
}

// ─── NSIS extraction via the nsis crate ──────────────────────────────

fn extract_nsis(
    src: &Path,
    dest: &Path,
    filter: Option<&[&str]>,
    emitter: &Option<mpsc::UnboundedSender<Event>>,
) -> Fallible<()> {
    let data = std::fs::read(src)
        .map_err(|e| Error::ExtractionFailed(format!("cannot read {}: {}", src.display(), e)))?;

    // Parse with a generous decompression budget. The crate's default
    // (64 MiB) bounds solid streams via DecodeLimit::Truncate, so large solid
    // installers would fail with a confusing bounds error and fall back to
    // 7z.exe. 512 MiB covers real-world installers (Obsidian's
    // electron-builder payload alone is ~114 MiB decompressed). Upstream 0.4.0
    // reports over-budget files with Error::OutputTooLarge instead of silent
    // truncation.
    let installer = nsis::NsisInstaller::builder(&data)
        .max_decompressed_size(512 * 1024 * 1024)
        .parse()
        .map_err(|e| Error::ExtractionFailed(format!("nsis parse error: {}", e)))?;

    // 7-Zip derives each file's destination from the *instruction stream*:
    // `SetOutPath` instructions track the current install directory and every
    // EW_EXTRACTFILE is written under it. Upstream `files()` already walks the
    // stream (EW_CREATEDIR / $OUTDIR assignment) and `dest_path()` yields the
    // installer's own destination path; `to_install_path()` renders it in
    // 7-Zip's form — `$INSTDIR\` prefix stripped, `$VAR` directories kept
    // literally (`$PLUGINSDIR\app-64.7z`), backslash separators.
    // Collect each file's destination path and a zero-copy view of its payload
    // in a single pass, then fan decompression + disk write out to worker
    // threads. Non-solid installers (e.g. we-meet: 6206 files, ~536 MB of
    // decompressed LZMA) hold every file in an independent stream, so the decode
    // itself parallelizes; solid installers are already decoded once by the
    // crate (payload is a slice of the solid buffer), so at least the writes go
    // in parallel. Progress is throttled like the zip/7z paths.
    let method = installer.compression();
    let budget = installer.max_decompressed_size();
    // Stored per file: destination path, payload offset+length within the
    // source buffer (original file for non-solid, the crate's once-decoded
    // solid buffer for solid), and whether the stream is compressed. Workers
    // slice the shared source by these offsets — zero-copy, no upfront copy
    // of ~500 MB of payloads.
    let solid = installer.compression_mode() == nsis::decompress::CompressionMode::Solid;
    let mut files: Vec<(String, usize, usize, bool)> = Vec::new();
    for result in installer.files() {
        let file =
            result.map_err(|e| Error::ExtractionFailed(format!("nsis file error: {}", e)))?;
        let rel = file
            .dest_path()
            .map_err(|e| Error::ExtractionFailed(format!("nsis dest_path error: {}", e)))?
            .to_install_path();
        if rel.is_empty() {
            continue;
        }
        if let Some(f) = filter
            && !f.iter().any(|d| rel.starts_with(d))
        {
            continue;
        }
        // NSIS paths use backslashes and keep their `$VAR` directories
        // literally (`$PLUGINSDIR\app-64.7z`) — pre_install scripts refer to
        // them by that exact name, matching what 7z.exe produces.
        let rel_slashes = rel.replace('\\', "/");
        let target = strip_dir(&rel_slashes, filter).unwrap_or(rel_slashes);
        if Path::new(&target)
            .components()
            .any(|c| c == Component::ParentDir)
        {
            return Err(Error::PathTraversalDetected(format!("nsis: {}", target)));
        }
        // Locate the payload within the shared source. Non-solid entries
        // are stored at `data_block_offset` past the data block start in the
        // original file; solid entries are offsets into the decompressed
        // solid buffer. Either way the payload follows a 4-byte length prefix.
        let base = if solid {
            file.data_block_offset() as usize
        } else {
            installer
                .data_block_offset()
                .saturating_add(file.data_block_offset() as usize)
        };
        let payload_off = base + 4;
        let payload_len = file.data().len();
        files.push((target, payload_off, payload_len, file.is_compressed()));
    }
    let total = files.len();

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let workers = total
        .min(
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
        )
        .max(1);
    let next = AtomicUsize::new(0);
    let errors = Mutex::new(Vec::<String>::new());
    let next_ref = &next;
    let errors_ref = &errors;
    let files_ref = &files;
    // Shared payload source: the original file bytes (non-solid) or the
    // crate's once-decompressed solid buffer (solid). Immutable, so worker
    // threads read it concurrently without contention.
    let source: &[u8] = if solid { installer.solid_data() } else { &data };
    let dest_buf = dest.to_path_buf();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let dest = dest_buf.clone();
            scope.spawn(move || {
                loop {
                    let i = next_ref.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    let (target, payload_off, payload_len, is_compressed) = &files_ref[i];
                    // Decompress the (independent) stream. A stored entry just
                    // copies its already-raw payload.
                    let payload = source
                        .get(*payload_off..*payload_off + *payload_len)
                        .unwrap_or(&[]);
                    let content: Vec<u8> = if *is_compressed {
                        match nsis::decompress::decompress_block(
                            payload,
                            method,
                            nsis::decompress::DecodeLimit::Capped(budget),
                        ) {
                            Ok(decoded) => decoded.data,
                            Err(e) => {
                                errors_ref.lock().unwrap().push(e.to_string());
                                continue;
                            }
                        }
                    } else {
                        payload.to_vec()
                    };
                    let target_path = dest.join(target);
                    if let Some(parent) = target_path.parent()
                        && let Err(e) = crate::internal::fs::ensure_dir(parent)
                    {
                        errors_ref.lock().unwrap().push(e.to_string());
                        continue;
                    }
                    if let Err(e) = std::fs::write(&target_path, &content) {
                        errors_ref.lock().unwrap().push(e.to_string());
                        continue;
                    }
                    emit_extract_progress(emitter, i, Some(total));
                }
            });
        }
    });

    if let Some(e) = errors_ref.lock().unwrap().first() {
        return Err(Error::ExtractionFailed(format!(
            "nsis extract error: {}",
            e
        )));
    }

    // Uninstaller stub: 7-Zip also emits `Uninstall.exe` from the
    // EW_WRITEUNINSTALLER payload (the crate skips the icon/patch prefix and
    // re-attaches the installer's own PE stub to the decompressed overlay).
    for (i, result) in installer.uninstallers().enumerate() {
        let uninstaller = result
            .map_err(|e| Error::ExtractionFailed(format!("nsis uninstaller error: {}", e)))?;
        let rel = uninstaller
            .path()
            .map_err(|e| Error::ExtractionFailed(format!("nsis uninstaller name error: {}", e)))?
            .to_install_path();
        if rel.is_empty() {
            continue;
        }
        if let Some(f) = filter
            && !f.iter().any(|d| rel.starts_with(d))
        {
            continue;
        }
        emit_extract_progress(emitter, i, None);
        let rel_slashes = rel.replace('\\', "/");
        let target = strip_dir(&rel_slashes, filter).unwrap_or(rel_slashes);
        if Path::new(&target)
            .components()
            .any(|c| c == Component::ParentDir)
        {
            return Err(Error::PathTraversalDetected(format!("nsis: {}", target)));
        }
        let target_path = dest.join(&target);
        if let Some(parent) = target_path.parent() {
            crate::internal::fs::ensure_dir(parent)?;
        }
        // A broken uninstaller overlay must not fail the whole extraction
        // (the payload files above are already written).
        let Ok(content) = uninstaller.decompress() else {
            continue;
        };
        std::fs::write(&target_path, &content).map_err(|e| {
            Error::ExtractionFailed(format!("cannot write {}: {}", target_path.display(), e))
        })?;
    }
    Ok(())
}

// ─── Helpers ─────────────────────────────────────────────────────────

/// Emit an extraction progress event: a bare `n/total` counter (no filename —
/// users don't care which file is being written), throttled to every
/// `EXTRACT_PROGRESS_THROTTLE` entries plus the final one, so archives with
/// thousands of files (e.g. git's mingw64 tzdata) don't flood the event bus
/// and terminal with per-file redraws. Formats without a known total emit
/// nothing (Start/Done feedback is enough).
fn emit_extract_progress(
    emitter: &Option<mpsc::UnboundedSender<Event>>,
    i: usize,
    total: Option<usize>,
) {
    const THROTTLE: usize = 50;
    let Some(total) = total else {
        return;
    };
    if !i.is_multiple_of(THROTTLE) && i + 1 != total {
        return;
    }
    if let Some(tx) = emitter {
        let _ = tx.send(Event::PackageExtractProgress(format!(
            "{}/{}",
            i + 1,
            total
        )));
    }
}

/// Strip common Inno Setup path constants from a destination path.
///
/// `{app}` → stripped (the app directory IS our extraction root)
/// `{group}` → stripped (start menu group, no meaning in Scoop)
/// `{sys}` → kept as-is (system directory, unusual but possible)
fn strip_innopath(path: &str) -> &str {
    if let Some(rest) = path
        .strip_prefix("{app}")
        .or_else(|| path.strip_prefix("{group}"))
    {
        rest.trim_start_matches('\\').trim_start_matches('/')
    } else if let Some(rest) = path.strip_prefix("{autopf}") {
        rest.trim_start_matches('\\').trim_start_matches('/')
    } else if let Some(rest) = path.strip_prefix("{commonpf}") {
        rest.trim_start_matches('\\').trim_start_matches('/')
    } else {
        path
    }
}

/// Strip the extract_dir prefix from a path inside the archive.
fn strip_dir(path: &str, filter: Option<&[&str]>) -> Option<String> {
    let filter = filter?;
    for prefix in filter {
        let prefix = if prefix.ends_with('/') {
            prefix.to_string()
        } else {
            format!("{}/", prefix)
        };
        if let Some(rest) = path.strip_prefix(&prefix) {
            return Some(rest.to_string());
        }
        // also try without trailing slash
        let trimmed = prefix.trim_end_matches('/');
        if let Some(rest) = path.strip_prefix(trimmed).and_then(|r| {
            if r.is_empty() || r.starts_with('/') || r.starts_with('\\') {
                Some(r.trim_start_matches('/').trim_start_matches('\\'))
            } else {
                None
            }
        }) {
            return Some(rest.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Infra trait (archive capability)
// ---------------------------------------------------------------------------

/// The archive-extraction capability of a session.
///
/// The default implementation ([`RealArchive`]) wraps the free functions
/// above verbatim; tests inject an in-memory fake via [`Session::set_archive`]
/// to avoid touching real archive files. Lives in the tool layer. The
/// progress callback (`emitter`) semantics are preserved exactly.
#[async_trait::async_trait]
pub trait Archive: Send + Sync {
    /// Detect the archive format from a filename extension.
    fn detect_format(&self, filename: &str) -> Option<&'static str>;

    /// Extract an archive file to a destination directory.
    async fn extract(
        &self,
        cache_path: &Path,
        dest_dir: &Path,
        extract_dir: Option<&[&str]>,
        extract_to: Option<&[&str]>,
        innosetup: bool,
        emitter: &Option<mpsc::UnboundedSender<Event>>,
    ) -> Fallible<()>;

    /// Extract a `[[HOK_EXTRACT]]` marker using the extractor its declared
    /// `format` names, instead of re-deriving a format from `cache_path`.
    ///
    /// Separate from [`Archive::extract`] on purpose: the downloaded-archive
    /// path must keep dispatching by filename ([`detect_format`]); only a
    /// marker carries a declared format, and only a marker can be a renamed or
    /// suffix-less download that the filename cannot identify.
    async fn extract_marker(
        &self,
        format: &str,
        cache_path: &Path,
        dest_dir: &Path,
        extract_dir: Option<&[&str]>,
        emitter: &Option<mpsc::UnboundedSender<Event>>,
    ) -> Fallible<()>;

    /// Extract a `[[HOK_EXTRACT]]` marker that carried `Expand-*Archive` CLI
    /// options (`-Switches` / `-Overwrite`), by handing them to the tool that
    /// defines them (`7z.exe` / `innounp.exe` / `lessmsi.exe`).
    ///
    /// Separate from [`Archive::extract`] on purpose: a marker without options
    /// must keep the native backend byte-for-byte, while these options are the
    /// CLI's own arguments and cannot be honoured by re-decoding natively
    /// without re-implementing 7-Zip's option semantics.
    async fn extract_script_cli(
        &self,
        format: &str,
        cache_path: &Path,
        dest_dir: &Path,
        extract_dir: Option<&[&str]>,
        cli: &ScriptCliOptions,
        emitter: &Option<mpsc::UnboundedSender<Event>>,
    ) -> Fallible<()>;
}

/// Default archive implementation wrapping the free functions above.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealArchive;

#[async_trait::async_trait]
impl Archive for RealArchive {
    fn detect_format(&self, filename: &str) -> Option<&'static str> {
        detect_format(filename)
    }

    async fn extract(
        &self,
        cache_path: &Path,
        dest_dir: &Path,
        extract_dir: Option<&[&str]>,
        extract_to: Option<&[&str]>,
        innosetup: bool,
        emitter: &Option<mpsc::UnboundedSender<Event>>,
    ) -> Fallible<()> {
        // Extraction (7z/zip/tar/rar decoding + disk writes) is CPU/IO
        // intensive and blocking: offload it to the tokio blocking pool so a
        // long extract never occupies a runtime worker thread. The emitter
        // (a tokio `Sender`) is `Send`, so progress events stay in-band and
        // keep firing from inside the blocking closure.
        let cache_path = cache_path.to_owned();
        let dest_dir = dest_dir.to_owned();
        let extract_dir = extract_dir.map(|d| d.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let extract_to = extract_to.map(|d| d.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let emitter = emitter.clone();
        tokio::task::spawn_blocking(move || {
            let extract_dir = extract_dir
                .as_deref()
                .map(|d| d.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            let extract_to = extract_to
                .as_deref()
                .map(|d| d.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            extract(
                &cache_path,
                &dest_dir,
                extract_dir.as_deref(),
                extract_to.as_deref(),
                innosetup,
                &emitter,
            )
        })
        .await
        .map_err(|e| Error::Custom(format!("extract task panicked: {}", e)))?
    }

    async fn extract_marker(
        &self,
        format: &str,
        cache_path: &Path,
        dest_dir: &Path,
        extract_dir: Option<&[&str]>,
        emitter: &Option<mpsc::UnboundedSender<Event>>,
    ) -> Fallible<()> {
        // Same reasoning as `extract`: decoding + disk writes are blocking.
        let format = format.to_owned();
        let cache_path = cache_path.to_owned();
        let dest_dir = dest_dir.to_owned();
        let extract_dir = extract_dir.map(|d| d.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let emitter = emitter.clone();
        tokio::task::spawn_blocking(move || {
            let extract_dir = extract_dir
                .as_deref()
                .map(|d| d.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            extract_by_marker_format(
                &format,
                &cache_path,
                &dest_dir,
                extract_dir.as_deref(),
                &emitter,
            )
        })
        .await
        .map_err(|e| Error::Custom(format!("extract marker task panicked: {}", e)))?
    }

    async fn extract_script_cli(
        &self,
        format: &str,
        cache_path: &Path,
        dest_dir: &Path,
        extract_dir: Option<&[&str]>,
        cli: &ScriptCliOptions,
        emitter: &Option<mpsc::UnboundedSender<Event>>,
    ) -> Fallible<()> {
        // Same reasoning as `extract`: spawning and waiting on an external
        // tool is blocking work and must not occupy a runtime worker.
        let format = format.to_owned();
        let cache_path = cache_path.to_owned();
        let dest_dir = dest_dir.to_owned();
        let extract_dir = extract_dir.map(|d| d.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let cli = cli.clone();
        let emitter = emitter.clone();
        tokio::task::spawn_blocking(move || {
            let extract_dir = extract_dir
                .as_deref()
                .map(|d| d.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            extract_with_cli(
                &format,
                &cache_path,
                &dest_dir,
                extract_dir.as_deref(),
                &cli,
                &emitter,
            )
        })
        .await
        .map_err(|e| Error::Custom(format!("extract task panicked: {}", e)))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Extract an electron-builder NSIS installer (the real-world
    /// $PLUGINSDIR\app-64.7z payload) and verify the payload file is
    /// written with its literal directory. Ignored by default — run
    /// manually on a machine that has the sample (a renamed NSIS installer
    /// at `D:\App\Scoop\cache\Obsidian#1.13.6#3cb95fb.7z`). Verified
    /// 2026-08-12: the extracted app-64.7z (114 MiB) matched 7z.exe output
    /// byte-for-byte.
    #[test]
    #[ignore = "requires local NSIS installer sample"]
    fn extract_nsis_electron_builder_corpus() {
        let path = r"D:\App\Scoop\cache\Obsidian#1.13.6#3cb95fb.7z";
        let dest = crate::test_utils::tmpdir("nsis_obsidian");
        extract_nsis(std::path::Path::new(path), &dest, None, &None).unwrap();
        // pre_install scripts reference the payload by its literal $PLUGINSDIR
        // path (Expand-7zipArchive $dir\$PLUGINSDIR\app-64.7z).
        let app7z = dest.join("$PLUGINSDIR").join("app-64.7z");
        assert!(app7z.exists(), "missing $PLUGINSDIR\\app-64.7z");
        assert!(
            std::fs::metadata(&app7z)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        );
    }

    /// Path to a committed 7z fixture (see `tests/fixtures/7z/README.md`).
    fn sevenz_fixture(rel: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/7z")
            .join(rel)
    }

    /// Stream-less 7z entries must be materialized: empty files and *every*
    /// directory entry (empty ones included) belong to no block, so the
    /// block-parallel decoder never visits them. Regression guard for the bug
    /// that silently dropped files like `npm\.npmrc` / `py.typed` / empty
    /// `__init__.py` from real archives (reproduced against the `nodejs`
    /// package's `node-v26.9.0-win-x64.7z`).
    #[test]
    fn test_extract_7z_empty_entries() {
        let src = sevenz_fixture("empty-entries.7z");
        let dest = crate::test_utils::tmpdir("7z_empty_entries");
        extract_pseudo_7z(&src, &dest, None, &None).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("plain.txt")).unwrap(),
            "hello"
        );
        for empty in ["empty.txt", "sub/empty2.txt"] {
            let path = dest.join(empty);
            assert!(path.is_file(), "empty file dropped: {empty}");
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        }
        for dir in ["emptydir", "sub", "sub/emptydir2"] {
            assert!(dest.join(dir).is_dir(), "directory missing: {dir}");
        }
    }

    /// The stream-less pass must honour `extract_dir` like the block pass
    /// does: only the filtered subtree lands, with its prefix stripped.
    #[test]
    fn test_extract_7z_empty_entries_with_extract_dir() {
        let src = sevenz_fixture("empty-entries.7z");
        let dest = crate::test_utils::tmpdir("7z_empty_entries_filtered");
        extract_pseudo_7z(&src, &dest, Some(&["sub"]), &None).unwrap();

        let empty = dest.join("empty2.txt");
        assert!(empty.is_file(), "filtered empty file dropped");
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
        assert!(
            dest.join("emptydir2").is_dir(),
            "filtered empty dir missing"
        );
        assert!(!dest.join("plain.txt").exists(), "filter leaked plain.txt");
        assert!(!dest.join("empty.txt").exists(), "filter leaked empty.txt");
    }

    #[test]
    fn test_detect_format() {
        assert_eq!(detect_format("foo.7z"), Some("7z"));
        assert_eq!(detect_format("foo.zip"), Some("zip"));
        assert_eq!(detect_format("foo.nupkg"), Some("zip"));
        assert_eq!(detect_format("foo.tar"), Some("tar"));
        assert_eq!(detect_format("foo.tar.gz"), Some("gz"));
        assert_eq!(detect_format("foo.tgz"), Some("gz"));
        assert_eq!(detect_format("foo.tar.bz2"), Some("bz2"));
        assert_eq!(detect_format("foo.tar.xz"), Some("xz"));
        assert_eq!(detect_format("foo.rar"), Some("rar"));
        assert_eq!(detect_format("foo.lzh"), Some("lzh"));
        assert_eq!(detect_format("foo.iso"), Some("iso"));
        assert_eq!(detect_format("foo.msi"), Some("msi"));
        assert_eq!(detect_format("foo.zst"), Some("zst"));
        assert_eq!(detect_format("foo.exe"), None);
        // Upstream's `switch -regex` is case-insensitive (lib/decompress.ps1:25-48),
        // so an uppercase extension must still be recognised as an archive —
        // otherwise the download is copied into the version dir as a plain file.
        assert_eq!(detect_format("Foo.ZIP"), Some("zip"));
        assert_eq!(detect_format("Setup.7Z"), Some("7z"));
        assert_eq!(detect_format("App.TAR.GZ"), Some("gz"));
        assert_eq!(detect_format("App.MSI"), Some("msi"));
        assert_eq!(detect_format("App.EXE"), None);
        // Renamed downloads (`#/dl.7z_`): the non-marker path still cannot
        // name them, which is exactly why a marker's declared format must
        // drive its extraction (X6).
        assert_eq!(detect_format("dl.7z_"), None);
        assert_eq!(detect_format("64bit.zip_"), None);
        assert_eq!(detect_format(""), None);
    }

    /// The marker-format dispatch's native-name predicate must not drift from
    /// the decoder table: every name it accepts must be one `extract_by_format`
    /// decodes rather than rejects as "unsupported format".
    #[test]
    fn test_native_format_predicate_matches_dispatch() {
        let dest = tmpdir("native_format_predicate");
        for name in [
            "7z", "zip", "tar", "gz", "bz2", "xz", "zst", "rar", "lzh", "iso", "msi",
        ] {
            assert!(is_native_format(name), "{name} must be a native format");
            let err = extract_by_format(name, Path::new("does-not-exist"), &dest, None, &None)
                .unwrap_err();
            assert!(
                !err.to_string().contains("unsupported format"),
                "{name} reached the unsupported arm: {err}"
            );
        }
        for name in ["", "banana", "zstd", "exe", "nupkg"] {
            assert!(
                !is_native_format(name),
                "{name} must not be a native format"
            );
        }
    }

    #[test]
    fn test_classify_installer() {
        use InstallerKind::*;

        // NSIS (electron-builder etc.) — marker in the stub
        let nsis = b"MZ\x90\x00\x03Nullsoft Install System v3.08";
        assert_eq!(classify_installer(nsis), Nsis);

        // FirstHeader-magic-only NSIS (AltSnap-style)
        let fh = b"MZ\x90\x00\x03\xef\xbe\xad\xdeNullsoftInst";
        assert_eq!(classify_installer(fh), Nsis);

        // Inno Setup — marker in the stub
        let inno = b"MZ\x90\x00\x03Inno Setup Setup Data (5.8.3)";
        assert_eq!(classify_installer(inno), Inno);

        // Plain PE without installer markers
        let sfx = b"MZ\x90\x00\x03\x00\x00\x00\x00\x00";
        assert_eq!(classify_installer(sfx), None);

        // Non-PE data
        assert_eq!(classify_installer(b"not a PE"), None);
        assert_eq!(classify_installer(b"7z\xbc\xaf\x27\x1c random data"), None);

        // Marker beyond the 1 MiB scan limit is ignored (payload area)
        let mut deep = Vec::from(b"MZ\x90\x00\x03".as_slice());
        deep.resize(INSTALLER_SIGNATURE_SCAN_LIMIT + 64, 0);
        deep[INSTALLER_SIGNATURE_SCAN_LIMIT + 10..][..NSIS_MARKER.len()]
            .copy_from_slice(NSIS_MARKER);
        assert_eq!(classify_installer(&deep), None);

        // ...and the FirstHeader magic is likewise bounded by the scan limit
        let mut deep2 = Vec::from(b"MZ\x90\x00\x03".as_slice());
        deep2.resize(INSTALLER_SIGNATURE_SCAN_LIMIT + 64, 0);
        deep2[INSTALLER_SIGNATURE_SCAN_LIMIT + 10..][..NSIS_FIRST_HEADER_MAGIC.len()]
            .copy_from_slice(NSIS_FIRST_HEADER_MAGIC);
        assert_eq!(classify_installer(&deep2), None);
    }

    #[test]
    fn test_strip_dir() {
        let filter = vec!["dir1"];
        assert_eq!(
            strip_dir("dir1/sub/a.txt", Some(&filter)),
            Some("sub/a.txt".into())
        );

        let filter2 = vec!["dir1/"];
        assert_eq!(
            strip_dir("dir1/sub/a.txt", Some(&filter2)),
            Some("sub/a.txt".into())
        );

        let filter3: Vec<&str> = vec![];
        assert_eq!(strip_dir("dir1/sub/a.txt", Some(&filter3)), None);
    }

    #[test]
    fn test_nsis_install_path_render() {
        // Upstream 0.4.0 owns the 7-Zip-style destination semantics
        // (`ExtractedFile::dest_path()` + `NsisString::to_install_path()`),
        // replacing our vendored `nsis_dest_path`. This pins the rendering
        // contract we depend on: a leading `$INSTDIR\` is stripped (the
        // install root IS the extraction root) and `$VAR` directories are
        // kept literally (`$PLUGINSDIR\app-64.7z`, which pre_install scripts
        // reference as-is).
        use nsis::strings::{NsisString, StringSegment};
        let lit = |s: &str| NsisString {
            segments: vec![StringSegment::Literal(s.into())],
        };
        assert_eq!(
            lit("$INSTDIR\\docs\\payload.txt").to_install_path(),
            "docs\\payload.txt"
        );
        assert_eq!(
            lit("$INSTDIR\\a\\sub\\x.bin").to_install_path(),
            "a\\sub\\x.bin"
        );
        // No $INSTDIR prefix → rendered verbatim (relative SetOutPath).
        assert_eq!(lit("Lang\\de_DE.ini").to_install_path(), "Lang\\de_DE.ini");
        // electron-builder: name carries its own literal $VAR directory.
        assert_eq!(
            lit("$PLUGINSDIR\\app-64.7z").to_install_path(),
            "$PLUGINSDIR\\app-64.7z"
        );
        assert_eq!(lit("config.ini").to_install_path(), "config.ini");
    }

    /// True when `dir` contains at least one file in a nested subdirectory.
    fn has_nested_file(dir: &std::path::Path) -> bool {
        fn walk(dir: &std::path::Path, nested: bool) -> bool {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return false;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && walk(&p, true) {
                    return true;
                }
                if nested && p.is_file() {
                    return true;
                }
            }
            false
        }
        walk(dir, false)
    }

    /// True when `dir` contains at least one file with a non-zero size.
    fn has_nonempty_file(dir: &std::path::Path) -> bool {
        fn walk(dir: &std::path::Path) -> bool {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return false;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && walk(&p) {
                    return true;
                }
                if p.is_file() && std::fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false) {
                    return true;
                }
            }
            false
        }
        walk(dir)
    }

    /// Extract a large solid NSIS installer with the raised decompression
    /// budget and verify the payload survives (no silent 64 MiB truncation).
    /// Point `NSIS_SAMPLE` at a solid installer whose decompressed size
    /// exceeds the crate default budget (e.g. makensis `SetCompressor /SOLID`
    /// with a >64 MiB payload) to run manually.
    #[test]
    #[ignore = "requires a large solid NSIS sample (NSIS_SAMPLE env)"]
    fn extract_nsis_large_solid_corpus() {
        let Ok(path) = std::env::var("NSIS_SAMPLE") else {
            return;
        };
        let dest = crate::test_utils::tmpdir("nsis_large_solid");
        extract_nsis(std::path::Path::new(&path), &dest, None, &None).unwrap();
        assert!(
            has_nonempty_file(&dest),
            "expected a non-empty payload in extraction of {path}"
        );
    }

    /// Extract a traditional NSIS installer (subdirectories via EW_CREATEDIR
    /// tracking) and verify the directory structure survives — the 7-Zip
    /// parity fix. Point `NSIS_SAMPLE` at such an installer (e.g. AltSnap's
    /// setup exe) to run manually.
    #[test]
    #[ignore = "requires a traditional NSIS installer sample (NSIS_SAMPLE env)"]
    fn extract_nsis_traditional_dir_corpus() {
        let Ok(path) = std::env::var("NSIS_SAMPLE") else {
            return;
        };
        let dest = crate::test_utils::tmpdir("nsis_traditional");
        extract_nsis(std::path::Path::new(&path), &dest, None, &None).unwrap();
        assert!(
            has_nested_file(&dest),
            "expected a nested directory in extraction of {path}"
        );
    }

    // ─── Integration tests ────────────────────────────────────────

    use crate::test_utils::tmpdir;

    fn create_test_zip(path: &std::path::Path) {
        use zip::CompressionMethod;
        use zip::ZipWriter;
        use zip::write::FileOptions;

        let file = std::fs::File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts: FileOptions<'_, ()> =
            FileOptions::default().compression_method(CompressionMethod::Stored);

        zip.add_directory("root/", opts).unwrap();
        zip.start_file("root/hello.txt", opts).unwrap();
        zip.write_all(b"Hello, World!").unwrap();
        zip.add_directory("root/sub/", opts).unwrap();
        zip.start_file("root/sub/deep.txt", opts).unwrap();
        zip.write_all(b"Deep content").unwrap();
        zip.finish().unwrap();
    }

    /// Windows-created zips sometimes use backslash separators in entry
    /// names (e.g. croc's release archive: `src\\codephrase\\`). The
    /// extractor must normalize `\\` to `/` so directory entries are
    /// recognised and files land under the same joined paths — without the
    /// fix a directory entry ending in `\\` is treated as a file and written
    /// to an illegal trailing-backslash path (os error 3 on Windows).
    #[test]
    fn test_extract_zip_backslash_separators() {
        use zip::CompressionMethod;
        use zip::ZipWriter;
        use zip::write::FileOptions;

        let dir = tmpdir("extract_zip_backslash");
        let archive_path = dir.join("backslash.zip");
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts: FileOptions<'_, ()> =
            FileOptions::default().compression_method(CompressionMethod::Stored);
        // Entry names use backslashes exactly as croc's release zip does.
        zip.add_directory("src\\codephrase\\", opts).unwrap();
        zip.start_file("src\\codephrase\\words.txt", opts).unwrap();
        zip.write_all(b"word list").unwrap();
        zip.start_file("croc.exe", opts).unwrap();
        zip.write_all(b"PE bytes").unwrap();
        zip.finish().unwrap();

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        extract(&archive_path, &dest, None, None, false, &None).unwrap();

        // Files must be extracted (backslashes treated as separators).
        assert!(dest.join("src/codephrase/words.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("src/codephrase/words.txt")).unwrap(),
            "word list"
        );
        assert!(dest.join("croc.exe").exists());
    }

    /// `find_embedded_zip_start` locates a ZIP payload behind a PE/SFX stub:
    /// the EOCD's `cd_offset` is relative to the *zip payload start*, so the
    /// computed offset must point at the zip (not the stub), and the
    /// extracted slice must parse via `ZipArchive`.
    #[test]
    fn find_embedded_zip_start_locates_payload_behind_stub() {
        use std::io::{Cursor, Read};

        // Build a real zip, then prepend a fake PE stub (MZ + junk + NSIS
        // marker to force the installer path away from plain zip dispatch).
        let mut zip_bytes = Vec::new();
        {
            let cursor = Cursor::new(&mut zip_bytes);
            let mut zip = zip::ZipWriter::new(cursor);
            let opts: zip::write::FileOptions<'_, ()> = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zip.start_file("payload.txt", opts).unwrap();
            zip.write_all(b"stub-hidden payload").unwrap();
            zip.finish().unwrap();
        }

        // Fake PE stub: "MZ" header + junk bytes padded to a fixed stub size.
        let mut stub = vec![0u8; 0x2000];
        stub[..4].copy_from_slice(b"MZ\x90\x00");
        stub[4..28].copy_from_slice(b"embedded installer stub\x00");
        let mut pe = stub;
        pe.extend_from_slice(&zip_bytes);

        let start = find_embedded_zip_start(&pe).expect("EOCD found behind stub");
        assert!(
            start >= 0x2000,
            "payload starts after the stub, got {start}"
        );
        // zip_start is where the EOCD's cd_offset is relative to; the first
        // local header may sit a few bytes later (e.g. 22-byte data-descriptor
        // / extra prefix), so don't assert PK at `start` itself.

        // The slice at `start` must parse as a zip.
        let mut archive = zip::ZipArchive::new(Cursor::new(&pe[start..])).unwrap();
        assert_eq!(archive.len(), 1);
        let mut entry = archive.by_index(0).unwrap();
        let mut out = String::new();
        entry.read_to_string(&mut out).unwrap();
        assert_eq!(out, "stub-hidden payload");
    }

    /// No EOCD → no embedded zip (a plain PE/EXE returns None, so the caller
    /// falls through to 7z.exe instead of mis-parsing).
    #[test]
    fn find_embedded_zip_start_none_for_plain_pe() {
        let mut data = vec![0u8; 0x1000];
        data[..4].copy_from_slice(b"MZ\x90\x00");
        assert_eq!(find_embedded_zip_start(&data), None);
    }

    /// End-to-end on a real PE-prefixed ZIP installer (Doubao's download:
    /// `Doubao_installer_*.exe`, cached as `doubao#<ver>#<hash>.7z`). Verifies
    /// the EOCD-derived start parses via the zip crate and extraction writes
    /// files. Point `DOUBAO_SAMPLE` at the cache file to run manually.
    #[test]
    #[ignore = "requires a local Doubao SFX sample (DOUBAO_SAMPLE env)"]
    fn extract_embedded_zip_doubao_corpus() {
        let Ok(path) = std::env::var("DOUBAO_SAMPLE") else {
            return;
        };
        let data = Arc::new(std::fs::read(&path).unwrap());
        assert!(data.starts_with(b"MZ"), "sample should be a PE file");

        let start =
            find_embedded_zip_start(&data).unwrap_or_else(|| panic!("no EOCD found in {path}"));
        let dest = tmpdir("doubao_sfx");
        extract_zip_embedded(data, start, &dest, None, &None).unwrap();
        assert!(
            has_nonempty_file(&dest),
            "expected a non-empty payload in extraction of {path}"
        );
    }

    fn create_test_tar_gz(path: &std::path::Path) {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use tar::Builder;

        let stagedir = tmpdir("tar_staging");
        std::fs::create_dir_all(stagedir.join("root/sub")).unwrap();
        std::fs::write(stagedir.join("root/hello.txt"), b"Hello, World!").unwrap();
        std::fs::write(stagedir.join("root/sub/deep.txt"), b"Deep content").unwrap();

        let file = std::fs::File::create(path).unwrap();
        let encoder = GzEncoder::new(file, Compression::fast());
        let mut tar = Builder::new(encoder);
        tar.append_path_with_name(stagedir.join("root/hello.txt"), "root/hello.txt")
            .unwrap();
        tar.append_path_with_name(stagedir.join("root/sub/deep.txt"), "root/sub/deep.txt")
            .unwrap();

        let encoder = tar.into_inner().unwrap();
        encoder.finish().unwrap();

        let _ = std::fs::remove_dir_all(&stagedir);
    }

    #[test]
    fn test_extract_zip_basic() {
        let dir = tmpdir("extract_zip_basic");
        let archive_path = dir.join("test.zip");
        create_test_zip(&archive_path);

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        extract(&archive_path, &dest, None, None, false, &None).unwrap();

        assert!(dest.join("root/hello.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("root/hello.txt")).unwrap(),
            "Hello, World!"
        );
        assert!(dest.join("root/sub/deep.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("root/sub/deep.txt")).unwrap(),
            "Deep content"
        );
    }

    #[test]
    fn test_extract_zip_with_extract_dir() {
        let dir = tmpdir("extract_zip_dir");
        let archive_path = dir.join("test.zip");
        create_test_zip(&archive_path);

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let filter = vec!["root/sub"];
        extract(&archive_path, &dest, Some(&filter), None, false, &None).unwrap();

        // hello.txt not extracted (not under root/sub)
        assert!(!dest.join("root/hello.txt").exists());
        // deep.txt extracted with prefix stripped
        assert!(dest.join("deep.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("deep.txt")).unwrap(),
            "Deep content"
        );
    }

    /// `promote_msi_content` strips the `SourceDir` wrapper (lessmsi/msiexec
    /// always produce it) and the manifest's `extract_dir` prefix, moving the
    /// payload up into `dest` exactly as Scoop's `Expand-MsiArchive` +
    /// `movedir` do.
    #[test]
    fn test_promote_msi_content_strips_extract_dir() {
        let dir = tmpdir("msi_promote");
        let dest = dir.join("out");
        std::fs::create_dir_all(dest.join("SourceDir/LLVM/bin")).unwrap();
        std::fs::create_dir_all(dest.join("SourceDir/LLVM/lib")).unwrap();
        std::fs::write(dest.join("SourceDir/LLVM/bin/llvm.exe"), b"PE").unwrap();
        std::fs::write(dest.join("SourceDir/LLVM/lib/llvm.lib"), b"LIB").unwrap();

        promote_msi_content(&dest, Some(&["LLVM"])).unwrap();

        // Payload promoted to the app root, prefix stripped.
        assert!(dest.join("bin/llvm.exe").exists());
        assert!(dest.join("lib/llvm.lib").exists());
        // SourceDir wrapper removed.
        assert!(!dest.join("SourceDir").exists());
    }

    /// Without an `extract_dir`, the whole `SourceDir` payload is promoted.
    #[test]
    fn test_promote_msi_content_no_extract_dir() {
        let dir = tmpdir("msi_promote_all");
        let dest = dir.join("out");
        std::fs::create_dir_all(dest.join("SourceDir/tools")).unwrap();
        std::fs::write(dest.join("SourceDir/tools/app.exe"), b"PE").unwrap();

        promote_msi_content(&dest, None).unwrap();

        assert!(dest.join("tools/app.exe").exists());
        assert!(!dest.join("SourceDir").exists());
    }

    #[test]
    fn test_extract_zip_with_extract_to() {
        let dir = tmpdir("extract_zip_to");
        let archive_path = dir.join("test.zip");
        create_test_zip(&archive_path);

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let subdir = vec!["myapp"];
        extract(&archive_path, &dest, None, Some(&subdir), false, &None).unwrap();

        // All files go under myapp/
        assert!(dest.join("myapp/root/hello.txt").exists());
        assert!(dest.join("myapp/root/sub/deep.txt").exists());
    }

    #[test]
    fn test_extract_tar_gz_basic() {
        let dir = tmpdir("extract_tar_gz");
        let archive_path = dir.join("test.tar.gz");
        create_test_tar_gz(&archive_path);

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        extract(&archive_path, &dest, None, None, false, &None).unwrap();

        assert!(dest.join("root/hello.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("root/hello.txt")).unwrap(),
            "Hello, World!"
        );
        assert!(dest.join("root/sub/deep.txt").exists());
    }

    #[test]
    fn test_extract_invalid_file() {
        let dir = tmpdir("extract_invalid");
        let archive_path = dir.join("not_an_archive.zip");
        std::fs::write(&archive_path, b"this is not a zip file").unwrap();

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let result = extract(&archive_path, &dest, None, None, false, &None);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::ExtractionFailed(msg) => {
                assert!(msg.contains("zip error"));
            }
            _ => panic!("expected ExtractionFailed error"),
        }
    }

    #[test]
    fn test_unknown_format() {
        let dir = tmpdir("unknown_format");
        let archive_path = dir.join("data.bin");
        std::fs::write(&archive_path, b"some random data").unwrap();

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        let result = extract(&archive_path, &dest, None, None, false, &None);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::ExtractionFailed(msg) => {
                assert!(msg.contains("unknown archive format"));
            }
            _ => panic!("expected ExtractionFailed error"),
        }
    }

    #[test]
    fn test_innosetup_falls_back_for_non_innosetup_file() {
        let dir = tmpdir("innosetup_notimpl");
        let archive_path = dir.join("setup.exe");
        std::fs::write(&archive_path, b"dummy exe").unwrap();

        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();

        // `innosetup: true` on a non-InnoSetup file: innospect rejects it, then
        // the installer classifier / external 7z fallback also fails. Extraction
        // must still error with ExtractionFailed.
        let result = extract(&archive_path, &dest, None, None, true, &None);
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::ExtractionFailed(_) => {}
            _ => panic!("expected ExtractionFailed error"),
        }
    }

    /// TEMP benchmark: 10000-file zip extraction with no progress events vs
    /// throttled progress events (sink does a real `\r` print + flush like
    /// scoop_handler). Measures whether the progress bar slows extraction.
    #[test]
    #[ignore = "temporary progress-overhead benchmark"]
    fn bench_progress_overhead() {
        use std::io::Write;
        use std::time::Instant;

        let dir = tmpdir("bench_progress");
        let zip_path = dir.join("many.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts: zip::write::FileOptions<'_, ()> = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for i in 0..10_000 {
                zw.start_file(format!("f{i:05}.txt"), opts).unwrap();
                zw.write_all(b"x").unwrap();
            }
            zw.finish().unwrap();
        }

        let run = |with_progress: bool| {
            let dest = dir.join(if with_progress { "out_p" } else { "out_n" });
            std::fs::create_dir_all(&dest).unwrap();
            let tx = if with_progress {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                std::thread::spawn(move || {
                    loop {
                        match rx.try_recv() {
                            Ok(Event::PackageExtractProgress(ctx)) => {
                                print!("\r\x1b[2K  {ctx}");
                                let _ = std::io::stdout().flush();
                            }
                            Ok(_) => {}
                            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                    }
                });
                Some(tx)
            } else {
                None
            };
            let t = Instant::now();
            extract_zip(&zip_path, &dest, None, &tx).unwrap();
            let elapsed = t.elapsed();
            drop(tx);
            elapsed
        };

        let t_none = run(false);
        let t_prog = run(true);
        println!("no-progress: {t_none:?}   throttled-progress: {t_prog:?}");
        assert!(
            t_prog.as_secs_f64() < t_none.as_secs_f64() * 5.0 + 0.5,
            "progress overhead too large: {t_none:?} vs {t_prog:?}"
        );
    }

    #[test]
    #[ignore = "temporary git 7z benchmark"]
    fn bench_git_7z_extract() {
        use std::time::Instant;
        let Ok(path) = std::env::var("GIT7Z_BENCH") else {
            return;
        };

        // decode-only: read all data, discard (no disk writes). The git
        // package is a 7z SFX (MZ header), so locate the embedded 7z like
        // extract_pseudo_7z does.
        let t = Instant::now();
        {
            let file_data = std::fs::read(&path).unwrap();
            const MAGIC: &[u8] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
            let pos = file_data
                .windows(MAGIC.len())
                .position(|w| w == MAGIC)
                .expect("embedded 7z magic");
            let mut reader = sevenz_rust2::ArchiveReader::new(
                std::io::Cursor::new(&file_data[pos..]),
                sevenz_rust2::Password::empty(),
            )
            .expect("ArchiveReader::new failed");
            reader
                .for_each_entries(
                    &mut |_e: &sevenz_rust2::ArchiveEntry, data: &mut dyn std::io::Read| {
                        let mut b = Vec::new();
                        data.read_to_end(&mut b)
                            .map_err(|e| sevenz_rust2::Error::Other(e.to_string().into()))?;
                        Ok(true)
                    },
                )
                .unwrap();
        }
        println!("decode-only: {:?}", t.elapsed());

        // Block layout + parallel decode ceiling (max block time).
        let file_data = std::fs::read(&path).unwrap();
        const MAGIC: &[u8] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
        let pos = file_data
            .windows(MAGIC.len())
            .position(|w| w == MAGIC)
            .expect("embedded 7z magic");
        let archive = sevenz_rust2::Archive::read(
            &mut std::io::Cursor::new(&file_data[pos..]),
            &sevenz_rust2::Password::empty(),
        )
        .expect("archive read");
        let mut total_unpack = 0u64;
        for (i, b) in archive.blocks.iter().enumerate() {
            let sz = b.get_unpack_size();
            total_unpack += sz;
            println!("block {i}: unpack={} MiB", sz / (1024 * 1024));
        }
        println!("total unpack: {} MiB", total_unpack / (1024 * 1024));

        let t = Instant::now();
        {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};
            let archive = Arc::new(archive);
            let password = Arc::new(sevenz_rust2::Password::empty());
            let next = Arc::new(AtomicUsize::new(0));
            let handles: Vec<_> = (0..archive.blocks.len().min(16))
                .map(|_| {
                    let archive = archive.clone();
                    let password = password.clone();
                    let next = next.clone();
                    let file_data = file_data.clone();
                    std::thread::spawn(move || {
                        loop {
                            let bi = next.fetch_add(1, Ordering::Relaxed);
                            if bi >= archive.blocks.len() {
                                break;
                            }
                            let mut src = std::io::Cursor::new(&file_data[pos..]);
                            let decoder = sevenz_rust2::BlockDecoder::new(
                                1, bi, &archive, &password, &mut src,
                            );
                            decoder
                                .for_each_entries(&mut |_e, r| {
                                    let mut b = Vec::new();
                                    r.read_to_end(&mut b).map_err(|e| {
                                        sevenz_rust2::Error::Other(e.to_string().into())
                                    })?;
                                    Ok(true)
                                })
                                .expect("block decode");
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            println!(
                "parallel decode-only ({} blocks): {:?}",
                archive.blocks.len(),
                t.elapsed()
            );
        }

        let dest = tmpdir("git7z_hok");
        let t = Instant::now();
        extract_pseudo_7z(std::path::Path::new(&path), &dest, None, &None).unwrap();
        println!("hok builtin extract git pkg: {:?}", t.elapsed());
    }
}

/// `.rar` extraction parity.
///
/// The baseline is a committed golden file, `tests/fixtures/rar/expected-trees.txt`,
/// recording for every fixture the relative path set, which entries are
/// directories, and the SHA-256 of every extracted file. It encodes the
/// behaviour of the `unrar` C++ decoder that `rars` replaced, so it is the
/// contract the extraction path has to keep.
///
/// It is regenerated from WinRAR's `Rar.exe` rather than from a Rust crate: the
/// reference decoder must share no code with the one under test. It is a
/// committed file rather than a live comparison on every run because the
/// original `unrar` crate was not safe to call repeatedly in one process —
/// measured, it aborted inside a core unsafe-precondition check
/// (`ptr::copy_nonoverlapping requires that both pointer arguments are aligned
/// and non-null`) in roughly 1 run in 20, while any single fixture survived 40
/// consecutive extractions, and such a process-level abort cannot be caught or
/// retried. Freezing the reference output also makes it reviewable: it appears
/// in the diff as the exact trees the extraction path must reproduce.
///
/// See `rar_regenerate_golden_baseline` below for how to regenerate it.
///
/// hok's own semantics (`extract_dir` stripping, traversal refusal) are pinned
/// by their own checks against hand-written expectations, so a shared
/// misunderstanding cannot hide on both sides of the comparison.
///
/// Fixture provenance, licence and the exact `Rar.exe` invocations that
/// produced each archive are documented in `tests/fixtures/rar/README.md`.
#[cfg(test)]
mod rar_fixtures {
    use super::*;
    use crate::test_utils::tmpdir;
    use sha2::{Digest, Sha256};

    /// One filesystem node in an extracted tree.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Node {
        Dir,
        File(Vec<u8>),
    }

    /// An extracted tree: relative paths (always `/`-separated) to nodes.
    type Tree = std::collections::BTreeMap<String, Node>;

    fn rar_fixture(rel: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rar")
            .join(rel)
    }

    /// Snapshot a directory tree so two extractions compare exactly: relative
    /// path set, file vs directory, and the bytes of every file.
    fn snapshot(root: &Path) -> Tree {
        fn walk(base: &Path, dir: &Path, out: &mut Tree) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .expect("walked path is below root")
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.is_dir() {
                    out.insert(rel, Node::Dir);
                    walk(base, &path, out);
                } else {
                    out.insert(
                        rel,
                        Node::File(std::fs::read(&path).expect("read extracted")),
                    );
                }
            }
        }
        let mut out = Tree::new();
        walk(root, root, &mut out);
        out
    }

    /// Run the production RAR path and snapshot what it wrote.
    fn hok_extract(archive: &Path, dest: &Path, filter: Option<&[&str]>) -> Fallible<Tree> {
        crate::internal::fs::ensure_dir(dest)?;
        extract_rar(archive, dest, filter, &None)?;
        Ok(snapshot(dest))
    }

    /// Fixtures the reference decoder reads, used for decoder parity.
    const PARITY_FIXTURES: &[&str] = &[
        // RAR5 (v6), produced by WinRAR 7.23 from content `gen-fixtures.ps1`
        // generates. `rar5-x86filter.rar` is made with `-mcx+`, and the
        // generator refuses to leave it in place unless `-mcx+` really does
        // produce a smaller archive than `-mcx-` for that payload, so the
        // fixture provably carries an x86-filtered stream.
        "rar5-normal.rar",
        "rar5-solid.rar",
        "rar5-store.rar",
        "rar5-x86filter.rar",
        "rar5-vol.part1.rar",
        // RAR4 (RAR 1.5-4.x), written by `examples/gen_rar_fixtures.rs`.
        // WinRAR 7.23 cannot create RAR4 at all (`-ma4` is an unknown option),
        // so these come from the rars writer instead.
        "rar4-normal.rar",
        "rar4-solid.rar",
        "rar4-store.rar",
        "rar4-largepayloads.rar",
        "rar4-vol.rar",
    ];

    // ─── Golden baseline ────────────────────────────────────────────────────

    fn golden_path() -> PathBuf {
        rar_fixture("expected-trees.txt")
    }

    /// Render one tree in the golden file's format. Files carry the SHA-256 of
    /// their bytes, so the file stays small and diff-friendly.
    fn render_tree(name: &str, tree: &Tree) -> String {
        let mut out = format!("[{name}]\n");
        for (rel, node) in tree {
            match node {
                Node::Dir => out.push_str(&format!("D {rel}\n")),
                Node::File(bytes) => {
                    out.push_str(&format!("F {rel} {}\n", hex_digest(bytes)));
                }
            }
        }
        out
    }

    /// Lowercase hex of a file's SHA-256. `sha2`'s digest type does not
    /// implement `LowerHex`, so the encoding is explicit.
    fn hex_digest(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let digest = Sha256::digest(bytes);
        let mut out = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// The same shape as a real tree, but with each file's bytes replaced by the
    /// hex SHA-256 of those bytes, so it compares against a golden section with
    /// a single `assert_eq!`.
    fn hashed(tree: &Tree) -> Tree {
        tree.iter()
            .map(|(rel, node)| {
                let node = match node {
                    Node::Dir => Node::Dir,
                    Node::File(bytes) => Node::File(hex_digest(bytes).into_bytes()),
                };
                (rel.clone(), node)
            })
            .collect()
    }

    /// Parse the golden file into fixture name -> hashed tree.
    ///
    /// The section under construction is tracked by name. It must not be found
    /// with `BTreeMap::last_entry`, which yields the greatest *key* rather than
    /// the most recent insert, and would silently attribute a section's lines to
    /// whichever section happens to sort last.
    fn parse_golden(text: &str) -> std::collections::BTreeMap<String, Tree> {
        let mut out: std::collections::BTreeMap<String, Tree> = std::collections::BTreeMap::new();
        let mut section = String::new();
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.to_string();
                out.entry(section.clone()).or_default();
                continue;
            }
            let current = out
                .get_mut(&section)
                .expect("golden entry appears before any section header");
            match line.split_once(' ') {
                Some(("D", rel)) => {
                    current.insert(rel.to_string(), Node::Dir);
                }
                Some(("F", rest)) => {
                    let (rel, hash) = rest.rsplit_once(' ').expect("F line carries a hash");
                    current.insert(rel.to_string(), Node::File(hash.as_bytes().to_vec()));
                }
                _ => panic!("unrecognised golden line: {line:?}"),
            }
        }
        out
    }

    // ─── Checks ─────────────────────────────────────────────────────────────

    /// No lock is needed here. While the production path was the `unrar`
    /// decoder these checks had to be serialised — `unrar` could not be driven
    /// from several threads in one process, and with libtest's default
    /// parallelism the suite aborted (`STATUS_ACCESS_VIOLATION`, or a core
    /// unsafe-precondition failure in `ptr::copy_nonoverlapping`) in roughly 2
    /// runs out of 15. The extraction path is pure Rust now, this module holds
    /// no C++ dependency at all, and the checks run in parallel.
    ///
    /// Decoder parity: the production path must reproduce the golden baseline
    /// exactly — same relative paths, same file/directory split, same bytes.
    #[test]
    fn rar_extraction_matches_the_golden_baseline() {
        let golden = parse_golden(
            &std::fs::read_to_string(golden_path())
                .expect("read tests/fixtures/rar/expected-trees.txt"),
        );
        for name in PARITY_FIXTURES {
            let archive = rar_fixture(name);
            assert!(archive.is_file(), "missing fixture: {}", archive.display());
            let actual = hok_extract(&archive, &tmpdir("rar_golden"), None)
                .unwrap_or_else(|e| panic!("{name}: extraction failed: {e}"));
            let want = golden
                .get(*name)
                .unwrap_or_else(|| panic!("golden file has no section [{name}]"));
            assert_eq!(
                want,
                &hashed(&actual),
                "fixture {name} differs from the golden baseline"
            );
        }
    }

    /// `extract_dir` semantics: only members under the prefix are written, and
    /// the prefix is stripped.
    ///
    /// Byte correctness of the unfiltered tree is the golden check's job, so
    /// this check derives its expected bytes from the production path's own
    /// unfiltered run and asserts only the filtering policy.
    #[test]
    fn rar_extract_dir_filters_and_strips_the_prefix() {
        let archive = rar_fixture("rar5-normal.rar");
        let full = hok_extract(&archive, &tmpdir("rar_filter_ref"), None).expect("unfiltered");

        let got = hok_extract(&archive, &tmpdir("rar_filter"), Some(&["sub"])).expect("filtered");

        let mut want = Tree::new();
        // `sub/deep/` -> `deep/`, `sub/nested.txt` -> `nested.txt`.
        want.insert("deep".into(), Node::Dir);
        want.insert("deep/leaf.bin".into(), full["sub/deep/leaf.bin"].clone());
        want.insert("nested.txt".into(), full["sub/nested.txt"].clone());
        assert_eq!(want, got, "extract_dir=[sub]");
    }

    /// A traversal fixture must never cause a write outside the destination.
    ///
    /// This is the security invariant, and it holds whichever way the backend
    /// reaches it. The two backends reach it differently, which is why the
    /// invariant — not a specific error variant — is what is pinned here:
    ///
    /// * the `unrar` backend sanitised `..` to `_` inside the C++ decoder
    ///   (`..\evil.txt` arrived as `.._evil.txt`), so `extract_rar`'s own
    ///   `ParentDir` guard never fired and the payload landed *inside* `dest`
    ///   under a rewritten name;
    /// * a backend that does not sanitise reaches the guard for real, which is
    ///   what `rar_path_traversal_is_refused` pins.
    #[test]
    fn rar_traversal_never_writes_outside_the_destination() {
        let archive = rar_fixture("traversal-rar5.rar");
        let root = tmpdir("rar_traversal");
        let dest = root.join("dest");
        // `dest.join("..\\evil.txt")` resolves to `root.join("evil.txt")`, so
        // that is exactly where an unguarded join would escape to.
        let escape_target = root.join("evil.txt");

        // Either outcome is acceptable here; the invariant is asserted below.
        let _ = extract_rar(&archive, &dest, None, &None);

        assert!(
            !escape_target.exists(),
            "extraction escaped the destination: {} was created",
            escape_target.display()
        );
    }

    /// A member whose name escapes the extraction root must be refused.
    ///
    /// The rars decoder reports the stored name, so `extract_rar`'s guard is
    /// live: the archive is rejected up front and nothing is written, not even
    /// the entries preceding the offending one. Under the previous backend this
    /// assertion could not hold at all — `unrar` sanitised `..` to `_` inside its
    /// C++ decoder, so the guard never saw a `ParentDir` component.
    #[test]
    fn rar_path_traversal_is_refused() {
        let archive = rar_fixture("traversal-rar5.rar");
        let root = tmpdir("rar_traversal_refused");
        let dest = root.join("dest");

        let err = extract_rar(&archive, &dest, None, &None)
            .expect_err("a member escaping the destination must be refused");
        assert!(
            matches!(err, Error::PathTraversalDetected(_)),
            "expected PathTraversalDetected, got {err:?}"
        );
        assert!(
            !root.join("evil.txt").exists(),
            "the refused archive still wrote outside the destination"
        );
        let wrote_entries = dest
            .read_dir()
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        assert!(
            !wrote_entries,
            "the refused archive wrote entries before being rejected"
        );
    }

    /// A truncated archive must fail cleanly, never panic.
    #[test]
    fn rar_truncated_archive_errors_without_panicking() {
        let archive = rar_fixture("rar5-truncated.rar");
        let err = extract_rar(&archive, &tmpdir("rar_truncated"), None, &None)
            .expect_err("truncated archive must not extract");
        assert!(
            matches!(err, Error::ExtractionFailed(_)),
            "expected ExtractionFailed, got {err:?}"
        );
    }

    /// An encrypted archive without a password must fail cleanly. hok's RAR path
    /// has no password plumbing, so this is the reachable behaviour for both the
    /// old and the new backend; the check pins that it stays an `Err` rather
    /// than a silent partial extraction.
    #[test]
    fn rar_encrypted_archive_errors_without_a_password() {
        let archive = rar_fixture("rar5-encrypted.rar");
        let err = extract_rar(&archive, &tmpdir("rar_encrypted"), None, &None)
            .expect_err("encrypted archive must not extract without a password");
        assert!(
            matches!(err, Error::ExtractionFailed(_)),
            "expected ExtractionFailed, got {err:?}"
        );
    }

    // ─── Golden regeneration (manual) ───────────────────────────────────────

    /// The reference RAR extractor used to regenerate the baseline.
    ///
    /// WinRAR's console `Rar.exe`, not a Rust crate: the baseline has to come
    /// from a decoder that shares no code with the one under test. Override
    /// with `HOK_RAR_EXE` — any `Rar.exe` or `UnRAR.exe` that can read the
    /// fixtures will do.
    fn rar_exe() -> PathBuf {
        std::env::var_os("HOK_RAR_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"D:\App\Scoop\apps\winrar\current\Rar.exe"))
    }

    /// The oracle: extract `archive` with `Rar.exe` into `dest`, then snapshot
    /// the result.
    ///
    /// Only reached by `rar_regenerate_golden_baseline`, which is `#[ignore]`d,
    /// so neither CI nor a plain `cargo test` needs WinRAR installed.
    fn rar_reference(archive: &Path, dest: &Path) -> Tree {
        let exe = rar_exe();
        assert!(
            exe.is_file(),
            "reference extractor not found at {}.\n\
             Install WinRAR (https://www.winrar.com/download/) or point HOK_RAR_EXE at any\n\
             `Rar.exe`/`UnRAR.exe` that can read the fixtures, then re-run.",
            exe.display()
        );
        crate::internal::fs::ensure_dir(dest).expect("create dest");

        // `x` keeps the stored directory structure, `-o+` overwrites, `-y`
        // answers every prompt. The destination needs a trailing separator to
        // be read as a directory rather than as another member filter.
        let target = format!("{}{}", dest.display(), std::path::MAIN_SEPARATOR);
        let output = Command::new(&exe)
            .arg("x")
            .arg("-o+")
            .arg("-y")
            .arg(archive)
            .arg(&target)
            .output()
            .unwrap_or_else(|e| panic!("running {}: {}", exe.display(), e));

        // 0 is success, 1 is "finished with a warning" — both extract.
        let code = output.status.code();
        assert!(
            matches!(code, Some(0) | Some(1)),
            "{} failed on {} (exit {:?})\nstdout:\n{}\nstderr:\n{}",
            exe.display(),
            archive.display(),
            code,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        snapshot(dest)
    }

    /// Re-derive `expected-trees.txt` from WinRAR's `Rar.exe`.
    ///
    /// ```text
    /// cargo test -p libscoop --lib rar_regenerate_golden_baseline -- --ignored
    /// ```
    ///
    /// `HOK_RAR_EXE` overrides the extractor path. Then review the resulting
    /// diff: every changed line is a claim about what the extraction path must
    /// produce.
    #[test]
    #[ignore = "regenerates the golden baseline with WinRAR's Rar.exe; run manually"]
    fn rar_regenerate_golden_baseline() {
        let mut out = String::from(
            "# Expected extraction trees for the RAR fixtures in this directory.\n\
             #\n\
             # Baseline decoder: WinRAR's `Rar.exe` (7.23 when this file was last\n\
             # regenerated). The trees were originally produced by the `unrar` 0.5 crate,\n\
             # i.e. a UnRAR 6.x generation; regenerating them with WinRAR 7.23 reproduced\n\
             # them byte for byte. A `D` line is a directory, an `F` line is a file\n\
             # followed by the SHA-256 of its extracted bytes.\n\
             #\n\
             # Regenerate with:\n\
             #   cargo test -p libscoop --lib rar_regenerate_golden_baseline -- --ignored\n\
             #\n\
             # Every line here is a claim the extraction path has to reproduce exactly;\n\
             # review the diff before accepting a regeneration.\n\n",
        );
        for name in PARITY_FIXTURES {
            let tree = rar_reference(&rar_fixture(name), &tmpdir("rar_golden_regen"));
            out.push_str(&render_tree(name, &tree));
            out.push('\n');
        }
        std::fs::write(golden_path(), out).expect("write golden file");
        eprintln!("wrote {}", golden_path().display());
    }

    // ─── Expand-*Archive CLI options (-Switches / -Overwrite) ─────────

    use std::ffi::OsString;

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// `7z.exe` for the CLI-path tests: `HOK_7Z_EXE`, then Scoop's shim, then
    /// `PATH`. `None` means "no 7zip on this machine" and the calling test
    /// returns early — CI has no 7zip installed and only exercises the native
    /// path, exactly like `pwsh_available` in `operations::script`.
    fn seven_zip_for_test() -> Option<PathBuf> {
        if let Some(exe) = std::env::var_os("HOK_7Z_EXE") {
            let exe = PathBuf::from(exe);
            return exe.is_file().then_some(exe);
        }
        let shim = helper_exe("7z");
        if shim.is_file() {
            return Some(shim);
        }
        Command::new("7z.exe")
            .arg("i")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()
            .is_some()
            .then(|| PathBuf::from("7z.exe"))
    }

    /// Official `Expand-7zipArchive` argument-list parity
    /// (`lib/decompress.ps1:94-106`): the `-ir!` include filter goes before the
    /// `-Switches`, and the `-ao*` overwrite switch after them.
    #[test]
    fn test_seven_zip_cli_args_match_official_scoop() {
        let src = Path::new(r"C:\pkg\dl.7z");
        let dest = Path::new(r"C:\pkg");

        // Plain call: no include filter, no switches, no overwrite.
        assert_eq!(
            seven_zip_cli_args(src, dest, None, &[], None),
            os_args(&[
                "x",
                r"C:\pkg\dl.7z",
                r"-oC:\pkg",
                "-xr!*.nsis",
                "-y",
                "-bso0",
                "-bsp1"
            ])
        );

        // `-ExtractDir` becomes `-ir!<dir>\*` (official `:96-98`).
        assert_eq!(
            seven_zip_cli_args(src, dest, Some("app"), &[], None),
            os_args(&[
                "x",
                r"C:\pkg\dl.7z",
                r"-oC:\pkg",
                "-xr!*.nsis",
                "-y",
                r"-ir!app\*",
                "-bso0",
                "-bsp1"
            ])
        );

        // Switches are appended verbatim (official `:99-101`), then `-ao*`
        // (official `:102-106`) — not the other way round.
        let cli = ScriptCliOptions {
            switches: vec!["-pSECRET".into(), "-xr!*.pdb".into()],
            overwrite: Some(Overwrite::Skip),
        };
        assert_eq!(
            seven_zip_cli_args(src, dest, Some("app"), &cli.switches, cli.overwrite),
            os_args(&[
                "x",
                r"C:\pkg\dl.7z",
                r"-oC:\pkg",
                "-xr!*.nsis",
                "-y",
                r"-ir!app\*",
                "-pSECRET",
                "-xr!*.pdb",
                "-aos",
                "-bso0",
                "-bsp1"
            ])
        );

        // A tar container drops the include filter on the first pass
        // (official `:95-98`).
        let tar = Path::new("pkg.tar.gz");
        assert_eq!(
            seven_zip_cli_args(tar, dest, Some("app"), &[], None),
            os_args(&[
                "x",
                "pkg.tar.gz",
                r"-oC:\pkg",
                "-xr!*.nsis",
                "-y",
                "-bso0",
                "-bsp1"
            ])
        );
    }

    /// Official `$IsTar` (`lib/decompress.ps1:95`) — a bare `.tar` is *not* a
    /// tar container there, only a compressed one or the `.t[abgpx]z2?` set.
    #[test]
    fn test_is_tar_container_matches_official() {
        for yes in [
            "pkg.tar.gz",
            "pkg.tar.bz2",
            "pkg.tar.xz",
            "pkg.tar.zst",
            "pkg.tgz",
            "pkg.tbz",
            "pkg.tbz2",
            "pkg.taz",
            "pkg.tpz",
            "pkg.txz",
        ] {
            assert!(is_tar_container(Path::new(yes)), "{yes} must be IsTar");
        }
        for no in ["pkg.tar", "pkg.7z", "dl.7z_", "pkg.zip", "pkg.tzst"] {
            assert!(!is_tar_container(Path::new(no)), "{no} must not be IsTar");
        }
    }

    /// `-Overwrite` values come from the marker lowercased (`all`/`skip`/
    /// `rename`) and map to 7-Zip's `-aoa`/`-aos`/`-aou`.
    #[test]
    fn test_overwrite_marker_values_map_to_7z_switches() {
        assert_eq!(Overwrite::from_marker("all"), Some(Overwrite::All));
        assert_eq!(Overwrite::from_marker("skip"), Some(Overwrite::Skip));
        assert_eq!(Overwrite::from_marker("rename"), Some(Overwrite::Rename));
        assert_eq!(Overwrite::from_marker("Skip"), None, "marker is lowercased");
        assert_eq!(Overwrite::from_marker(""), None);
        assert_eq!(Overwrite::All.as_7z_switch(), "-aoa");
        assert_eq!(Overwrite::Skip.as_7z_switch(), "-aos");
        assert_eq!(Overwrite::Rename.as_7z_switch(), "-aou");

        assert!(ScriptCliOptions::default().is_empty());
        let mut cli = ScriptCliOptions::default();
        cli.switches.push("-y".into());
        assert!(!cli.is_empty());
    }

    /// Official `Expand-InnoArchive` argument-list parity
    /// (`lib/decompress.ps1:245-253`), including the `-c` switch-regex branches.
    #[test]
    fn test_innounp_cli_args_match_official_scoop() {
        let src = Path::new(r"C:\pkg\setup.exe");
        let dest = Path::new(r"C:\pkg");

        assert_eq!(
            innounp_cli_args(src, dest, None, &[]),
            os_args(&["-x", r"-dC:\pkg", r"C:\pkg\setup.exe", "-y", "-c{app}"])
        );
        // Unanchored `ExtractDir` is rooted at `{app}`.
        assert_eq!(
            innounp_cli_args(src, dest, Some("bin"), &[]),
            os_args(&["-x", r"-dC:\pkg", r"C:\pkg\setup.exe", "-y", r"-c{app}\bin"])
        );
        // Already-anchored value is taken as-is.
        assert_eq!(
            innounp_cli_args(src, dest, Some(r"{app}\{tmp}"), &[]),
            os_args(&[
                "-x",
                r"-dC:\pkg",
                r"C:\pkg\setup.exe",
                "-y",
                r"-c{app}\{tmp}"
            ])
        );
        // `-Switches` are appended last (official `:251-253`).
        assert_eq!(
            innounp_cli_args(src, dest, None, &["-a".to_string()]),
            os_args(&[
                "-x",
                r"-dC:\pkg",
                r"C:\pkg\setup.exe",
                "-y",
                "-c{app}",
                "-a"
            ])
        );
    }

    /// `promote_extract_dir` hoists the `-ir!`-filtered subtree into `dest` and
    /// drops the emptied directories — official's `movedir` + empty-top
    /// cleanup (`lib/decompress.ps1:122-129`).
    #[test]
    fn test_promote_extract_dir_hoists_and_cleans_up() {
        let root = tmpdir("promote_extract_dir");
        let dest = root.join("dest");
        let nested = dest.join("a").join("b");
        crate::internal::fs::ensure_dir(&nested).unwrap();
        std::fs::write(nested.join("hello.txt"), b"hi").unwrap();
        crate::internal::fs::ensure_dir(&nested.join("sub")).unwrap();
        std::fs::write(nested.join("sub").join("deep.txt"), b"deep").unwrap();
        // An existing destination entry is replaced (robocopy /move semantics).
        std::fs::write(dest.join("hello.txt"), b"stale").unwrap();

        promote_extract_dir(&dest, r"a\b").unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("hello.txt")).unwrap(),
            "hi"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("sub").join("deep.txt")).unwrap(),
            "deep"
        );
        assert!(!dest.join("a").exists(), "emptied subtree must be removed");
    }

    /// Create a real 7z archive with `7z.exe` (optionally encrypted) so the CLI
    /// path can be exercised against the tool official Scoop also uses.
    fn create_7z(
        exe: &Path,
        archive: &Path,
        work: &Path,
        files: &[(&str, &str)],
        password: Option<&str>,
    ) {
        crate::internal::fs::ensure_dir(work).unwrap();
        for (name, body) in files {
            let path = work.join(name);
            if let Some(parent) = path.parent() {
                crate::internal::fs::ensure_dir(parent).unwrap();
            }
            std::fs::write(&path, body).unwrap();
        }
        let mut cmd = Command::new(exe);
        cmd.current_dir(work).arg("a").arg("-t7z");
        if let Some(password) = password {
            // `-mhe=on` also encrypts the header, like the `-p` corpora.
            cmd.arg(format!("-p{password}")).arg("-mhe=on");
        }
        cmd.arg(archive);
        for (name, _) in files {
            cmd.arg(name);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "7z a failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The load-bearing half of X5: an encrypted archive (the `-p` corpora,
    /// ~28 manifest lines) cannot be read natively without a password, and the
    /// `-Switches` field is what makes `7z.exe` decrypt it.
    #[test]
    fn test_cli_path_applies_password_switch() {
        let Some(exe) = seven_zip_for_test() else {
            eprintln!("skipping: no 7z.exe (HOK_7Z_EXE / Scoop shim / PATH)");
            return;
        };
        let root = tmpdir("cli_password");
        let archive = root.join("secret.7z");
        create_7z(
            &exe,
            &archive,
            &root.join("src"),
            &[("keep.txt", "SECRET-BODY")],
            Some("HOK-PW"),
        );

        // Native path, no switches: fails (or writes nothing) — the password
        // is not expressible there.
        let native_dest = root.join("native");
        let native = extract(&archive, &native_dest, None, None, false, &None);
        assert!(
            native.is_err() || !native_dest.join("keep.txt").exists(),
            "an encrypted archive must not yield its payload without a password"
        );

        // CLI path with `-p`: payload lands.
        let dest = root.join("dest");
        let cli = ScriptCliOptions {
            switches: vec!["-pHOK-PW".into()],
            overwrite: None,
        };
        extract_with_cli("7z", &archive, &dest, None, &cli, &None).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("keep.txt")).unwrap(),
            "SECRET-BODY"
        );
    }

    /// A switching option that *removes* content: `-xr!*.pdb` must keep the
    /// excluded file out of the extracted tree.
    #[test]
    fn test_cli_path_applies_exclude_switch() {
        let Some(exe) = seven_zip_for_test() else {
            eprintln!("skipping: no 7z.exe");
            return;
        };
        let root = tmpdir("cli_exclude");
        let archive = root.join("pkg.7z");
        create_7z(
            &exe,
            &archive,
            &root.join("src"),
            &[
                ("app/keep.txt", "keep"),
                ("app/drop.pdb", "pdb"),
                ("app/sub/deep.txt", "deep"),
            ],
            None,
        );

        let dest = root.join("dest");
        let cli = ScriptCliOptions {
            switches: vec!["-xr!*.pdb".into()],
            overwrite: None,
        };
        extract_with_cli("7z", &archive, &dest, None, &cli, &None).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("app/keep.txt")).unwrap(),
            "keep"
        );
        assert!(dest.join("app/sub/deep.txt").exists());
        assert!(
            !dest.join("app/drop.pdb").exists(),
            "-xr!*.pdb must keep drop.pdb out"
        );
    }

    /// `-Overwrite` parity: `All` replaces, `Skip` keeps the existing file,
    /// `Rename` writes alongside it — official's `-aoa`/`-aos`/`-aou`.
    #[test]
    fn test_cli_path_applies_overwrite_modes() {
        let Some(exe) = seven_zip_for_test() else {
            eprintln!("skipping: no 7z.exe");
            return;
        };
        let root = tmpdir("cli_overwrite");
        let archive = root.join("pkg.7z");
        create_7z(
            &exe,
            &archive,
            &root.join("src"),
            &[("keep.txt", "NEW")],
            None,
        );

        let run = |mode: Overwrite, dest: &Path| {
            crate::internal::fs::ensure_dir(dest).unwrap();
            std::fs::write(dest.join("keep.txt"), b"OLD").unwrap();
            let cli = ScriptCliOptions {
                switches: Vec::new(),
                overwrite: Some(mode),
            };
            extract_with_cli("7z", &archive, dest, None, &cli, &None).unwrap();
        };

        let all = root.join("all");
        run(Overwrite::All, &all);
        assert_eq!(
            std::fs::read_to_string(all.join("keep.txt")).unwrap(),
            "NEW"
        );

        let skip = root.join("skip");
        run(Overwrite::Skip, &skip);
        assert_eq!(
            std::fs::read_to_string(skip.join("keep.txt")).unwrap(),
            "OLD",
            "-aos must leave an existing file alone"
        );

        let rename = root.join("rename");
        run(Overwrite::Rename, &rename);
        assert_eq!(
            std::fs::read_to_string(rename.join("keep.txt")).unwrap(),
            "OLD",
            "-aou must keep the existing file"
        );
        let renamed = std::fs::read_dir(&rename)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n != "keep.txt")
            .unwrap_or_else(|| panic!("-aou wrote no renamed copy"));
        assert_eq!(
            std::fs::read_to_string(rename.join(&renamed)).unwrap(),
            "NEW",
            "the renamed copy must hold the archive's content"
        );
    }

    /// A `-ExtractDir` on the CLI path must produce the same layout as the
    /// native path: only that subtree, hoisted into `dest`.
    #[test]
    fn test_cli_path_extract_dir_matches_native_layout() {
        let Some(exe) = seven_zip_for_test() else {
            eprintln!("skipping: no 7z.exe");
            return;
        };
        let root = tmpdir("cli_extract_dir");
        let archive = root.join("pkg.7z");
        create_7z(
            &exe,
            &archive,
            &root.join("src"),
            &[("app/hello.txt", "hi"), ("other/skip.txt", "no")],
            None,
        );

        let dest = root.join("dest");
        let cli = ScriptCliOptions {
            switches: vec!["-t7z".into()],
            overwrite: None,
        };
        extract_with_cli("7z", &archive, &dest, Some(&["app"]), &cli, &None).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.join("hello.txt")).unwrap(),
            "hi"
        );
        assert!(
            !dest.join("app").exists(),
            "extract_dir subtree must be hoisted, not nested"
        );
        assert!(!dest.join("other").exists(), "filter leaked other/");
    }
}
