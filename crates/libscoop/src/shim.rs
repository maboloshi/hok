//! Shim generation for Scoop packages.
//!
//! A "shim" is a tiny executable that acts as a proxy for the real program,
//! adjusting environment variables (especially `PATH`) and arguments before
//! launching the target. This module handles creating and removing shims
//! for installed packages.
//!
//! # Design
//!
//! - **Embedded shim body**: The shim launcher is compiled as a separate crate
//!   (`hok-shim`) and embedded into the library at build time via
//!   `include!(concat!(env!("OUT_DIR"), "/embedded_shim.rs"))`. There is one
//!   body; the subsystem is picked per target from the target's own PE header
//!   (see [`internal::pe`]) and written into the shim as a flipped copy
//!   (upstream's `Set-PESubsystem`): GUI targets get a GUI-subsystem image (no
//!   console window on double-click), everything else keeps the console
//!   subsystem (the shell waits, so interactive children keep working).
//! - **Shim info file (`.shim`)**: Alongside each shim, a metadata file is
//!   written containing the *absolute* target path (upstream's
//!   `path = "$resolved_path"`), arguments, and shim type. This is
//!   read by `hok-shim` at runtime.
//! - **Conflict resolution**: Mirrors upstream Scoop's `warn_on_overwrite`:
//!   an existing shim is preserved by renaming it to `{name}.{ext}.{owner}`
//!   (e.g. `foo.ps1.scoop`) and a warning is emitted only when it belongs to
//!   a *different* package; same-package updates overwrite silently. Every
//!   generated file is treated as an ownership carrier, as upstream calls
//!   `warn_on_overwrite` per file (`$shim.ps1`, `$shim.cmd`, `$shim`).

#![allow(dead_code)]

use std::fs::DirEntry;
use std::path::{Path, PathBuf};
use tracing::debug;

use crate::{Event, Session, error::Fallible, internal, internal::env::EnvScope, package::Package};

include!(concat!(env!("OUT_DIR"), "/embedded_shim.rs"));

// ─── Ownership detection & conflict handling ────────────────────────────────

/// Generate an alternative filename for conflict resolution.
///
/// If the file has a non-empty extension: `stem.ext.pkg` (e.g. `foo.ps1.scoop`)
/// If the file has no extension:         `stem.pkg` (e.g. `foo.scoop`)
fn alt_filename(path: &Path, pkg: &str) -> PathBuf {
    // Path-like bin entries (e.g. "bin/") terminate in ".." or have no stem;
    // fall back to the whole file name so conflict backups keep a base.
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => path.with_file_name(format!("{}.{}.{}", stem, ext, pkg)),
        _ => path.with_file_name(format!("{}.{}", stem, pkg)),
    }
}

/// Determine the package an existing shim file belongs to by parsing the
/// target path it points at (upstream Scoop's `get_app_name_from_shim`).
///
/// Both path styles are recognized:
/// - absolute (upstream and current hok): `path = "C:\\...\\apps\\<pkg>\\current\\..."`
///   (.shim) and `@rem C:\\...\\apps\\<pkg>\\...` comment lines
///   (.cmd/.ps1/extension-less shims)
/// - legacy hok relative: `path = "~\\..\\apps\\<pkg>\\current\\..."` (.shim),
///   kept for shims written before hok switched to absolute paths
///
/// Returns `None` when the owner cannot be determined (unreadable file, or no
/// `apps\\<pkg>\\` segment) — upstream returns an empty string in that case
/// and the caller falls back to warn + overwrite.
fn shim_owner_package(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    owner_from_content(&content)
}

fn owner_from_content(content: &str) -> Option<String> {
    // Tokenize like the shortcut ownership probe: split on path separators,
    // keep "word" segments, then look for `apps -> <pkg> -> version-dir`.
    // The version-dir anchor (`current` or containing a digit) rejects
    // lookalikes such as a scoop root nested under an `apps` dir
    // (`D:\apps\scoop\apps\git\current\...` -> `git`, not `scoop`).
    let lower = content.to_ascii_lowercase();
    let mut words: Vec<String> = Vec::new();
    for seg in lower.split(['\\', '/', '\0']) {
        if seg.is_empty() {
            continue;
        }
        if seg.len() >= 2
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        {
            words.push(seg.to_owned());
        }
    }
    for w in words.windows(3) {
        if w[0] == "apps" && crate::internal::path::is_version_dir(&w[2]) {
            return Some(w[1].clone());
        }
    }
    None
}

/// Warn about and back up an existing shim file before overwriting it,
/// mirroring upstream Scoop's `warn_on_overwrite`:
///
/// - no existing file: nothing to do
/// - same package (e.g. a reinstall/update): silent overwrite
/// - another package: warn, then preserve the existing shim by renaming it to
///   `{name}.{ext}.{owner}` (suffix = the *old* owner, matching upstream's
///   `$shim.$shim_app`); a stale backup under the *new* package name is
///   removed first, as upstream does
/// - unparseable owner: warn + overwrite without a rename — upstream's empty
///   `$shim_app` also fails to produce a valid rename (a trailing-dot name)
///   and silently proceeds to overwrite
fn handle_existing_shim(session: &Session, path: &Path, pkg_name: &str) -> Fallible<()> {
    if !path.exists() {
        return Ok(());
    }

    let owner = shim_owner_package(path);
    let belongs_to_self = owner
        .as_deref()
        .is_some_and(|o| o.eq_ignore_ascii_case(pkg_name));
    if belongs_to_self {
        return Ok(());
    }

    if let Some(tx) = session.emitter() {
        let _ = tx.try_send(Event::PackageShimConflict(
            path.to_string_lossy().into_owned(),
        ));
    }

    if let Some(owner) = owner {
        // upstream: `Remove-Item "$shim.$path_app"` first, then
        // `Rename-Item $shim "$shim.$shim_app"`
        let stale = alt_filename(path, pkg_name);
        let _ = std::fs::remove_file(&stale);
        let backup = alt_filename(path, &owner);
        if backup.exists() {
            let _ = std::fs::remove_file(&backup);
        }
        // best-effort backup (upstream: -ErrorAction SilentlyContinue); on
        // failure the new shim simply overwrites the old one
        let _ = std::fs::rename(path, &backup);
    }
    Ok(())
}

/// Whether `name` is one of the main shim variants of `fname` (e.g. `foo.shim`
/// for `foo`), which are handled by their own loop iterations in `remove()`
/// rather than being backups — mirrors upstream `rm_shim`'s
/// `-Exclude '*.shim', '*.cmd', '*.ps1'`.
fn is_main_shim_variant(fname: &str, name: &str) -> bool {
    [".shim", ".cmd", ".ps1"]
        .iter()
        .any(|e| name == format!("{fname}{e}"))
}

#[derive(Debug)]
pub struct Shim<'a> {
    name: &'a str,
    real_name: &'a str,
    ty: ShimType,
    args: Option<Vec<&'a str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ShimType {
    /// Bash script
    ///
    /// A shim will be treated as a Bash script if it does not have a file
    /// extension.
    Bash,
    /// Batch script
    ///
    /// A shim will be treated as a Batch script if it has a `.bat`/`.cmd` file
    /// extension.
    Batch,

    /// Executable
    ///
    /// A shim will be treated as an executable if it has a `.exe`/`.com` file
    /// extension.
    Exe,

    /// Java JAR
    ///
    /// A shim will be treated as a Java JAR if it has a `.jar` file extension.
    Java,

    /// PowerShell script
    ///
    /// A shim will be treated as a PowerShell script if it has a `.ps1` file
    /// extension.
    PowerShell,

    /// Python script
    ///
    /// A shim will be treated as a Python script if it has a `.py` file
    /// extension.
    Python,
}

// ─── Shim model & generation ────────────────────────────────────────────────

/// Render one `args` value for the `.shim` metadata.
///
/// The shim treats the value as command-line text, so an element that is empty
/// or contains whitespace needs its own quote pair; everything else is written
/// verbatim (Scoop's `New-Shim` writes `args = $_` for every element).
fn shim_arg_line(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(char::is_whitespace) {
        format!("\"{arg}\"")
    } else {
        arg.to_string()
    }
}

/// Write the native shim for an executable target: the embedded hok-shim
/// stub (console/GUI variant chosen by the target's PE subsystem) plus the
/// `.shim` metadata file (the ownership carrier). Shared by the package
/// [`add`] path and the custom `hok shim add` command so the two cannot
/// drift.
fn write_exe_shim(
    session: &Session,
    shim: &Shim<'_>,
    target_abs: &str,
    shims_dir: &Path,
    owner: &str,
) -> Fallible<()> {
    // The body follows the target's PE subsystem: GUI targets get a
    // GUI-subsystem body (no console window on double-click; the invoking
    // shell does not wait), everything else a console one. A configured
    // template package provides the bytes; the embedded variants are the
    // fallback.
    let shim_bytes = template_body(session, internal::pe::is_gui(Path::new(target_abs)));

    // Use the embedded hok-shim binary as the native .exe shim
    let shim_exe = shims_dir.join(format!("{}.exe", shim.name));
    let shim_meta = shims_dir.join(format!("{}.shim", shim.name));

    // Upstream Scoop overwrites the .exe stub unconditionally
    // (Copy-Item -Force — it is a generic binary with no owner);
    // only the .shim metadata file carries ownership and gets the
    // `warn_on_overwrite` treatment.
    handle_existing_shim(session, &shim_meta, owner)?;

    // Write the embedded shim (selected variant)
    if let Err(e) = std::fs::write(&shim_exe, &shim_bytes) {
        // The stub cannot be overwritten while it is running
        // (e.g. `hok update hok` — the running hok was launched
        // through shims\hok.exe). The stub is version-independent
        // (it points at the `current` junction), so when the
        // target is the binary currently running, silently keep
        // the existing stub — it resolves to the new version
        // after `link_current`. Any other failure still aborts.
        let is_running_self = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
            .is_some_and(|stem| stem.eq_ignore_ascii_case(shim.name));
        if is_running_self && shim_exe.exists() {
            debug!(
                "shim stub '{}' is in use by the running process; keeping it",
                shim_exe.display()
            );
        } else {
            return Err(e.into());
        }
    }

    // Write .shim metadata file. Upstream writes an *absolute*
    // path (`path = "$resolved_path"`, where `$resolved_path` is
    // the `Convert-Path` result); hok previously wrote a
    // `~\..\apps\...` relative form.
    let mut meta_content = format!("path = \"{target_abs}\"\r\n");
    if let Some(args) = &shim.args {
        // Scoop's `New-Shim` writes one `args = ` line per element
        // (`lib/shim.ps1:216`), and the shim concatenates those values as
        // command-line text. Emitting one joined, wholly-quoted line instead
        // would turn `["--flag", "value"]` into a single quoted argument.
        // An element that is empty or contains whitespace still needs its own
        // quote pair to survive command-line tokenisation.
        for arg in args {
            meta_content.push_str(&format!("args = {}\r\n", shim_arg_line(arg)));
        }
    }
    std::fs::write(&shim_meta, meta_content.as_bytes())?;

    if let Some(tx) = session.emitter() {
        let _ = tx.try_send(Event::PackageShimAddProgress(
            shim_exe.file_name().unwrap().to_string_lossy().to_string(),
        ));
    }
    Ok(())
}

impl Shim<'_> {
    pub fn new(def: Vec<&str>) -> Shim<'_> {
        let length = def.len();
        assert_ne!(length, 0);

        let real_name = def[0];
        let name = if length == 1 {
            internal::path::leaf_base(real_name).unwrap_or(real_name)
        } else {
            def[1]
        };

        // A two-element bin (`[path, name]`) carries no args — upstream
        // `shim_def` yields an empty `$arg` and `if ($arg)` skips the
        // `args = ...` line in the `.shim` metadata. Map that to `None` so
        // callers never emit an empty `args = ""` line.
        let args = if def.len() <= 2 {
            None
        } else {
            Some(def[2..].to_vec())
        };

        let ty = Path::new(real_name)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| match ext.to_lowercase().as_str() {
                "bat" | "cmd" => ShimType::Batch,
                "exe" | "com" => ShimType::Exe,
                "jar" => ShimType::Java,
                "ps1" => ShimType::PowerShell,
                "py" => ShimType::Python,
                _ => ShimType::Bash,
            })
            .unwrap_or(ShimType::Bash);

        Shim {
            name,
            real_name,
            ty,
            args,
        }
    }
}

/// Add shims for a package.
pub fn add(session: &Session, package: &Package) -> Fallible<()> {
    let shims_dir = session.shims_dir();
    let apps_dir = session.apps_dir();
    internal::fs::ensure_dir(&shims_dir)?;

    if let Some(bins) = package.manifest().bin() {
        let pkg_name = package.name();
        // Runtime entry dir: `current` junction, or the version dir under
        // `NO_JUNCTION` (upstream `create_shims` receives the `link_current`
        // result as `$dir`).
        let version = package.effective_version();
        let version_dir = session.current_dir_name(&version);

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageShimAddStart(pkg_name.to_owned()));
        }

        for def in bins.into_iter().filter(|d| !d.is_empty()) {
            let shim = Shim::new(def);
            // Resolve the shim target the way upstream `create_shims` does
            // (`lib/install.ps1:182-189`) instead of blindly pointing at
            // `<app dir>\<bin[0]>`: a manifest whose `bin` names a file that
            // is not in the app dir (or nowhere) must abort, not leave a
            // silently broken shim behind.
            let target_abs = resolve_shim_target(&shim, &apps_dir, pkg_name, version_dir)?;

            // Upstream `shim()` puts the shims dir on the persistent PATH
            // before writing the files (`lib/core.ps1:951-952`); the first
            // shim of a package does the write, later ones see it present.
            persist_shims_dir(session, &shims_dir)?;

            write_shim(session, &shim, &target_abs, &shims_dir, pkg_name)?;
        }

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageShimAddDone);
        }
    }

    Ok(())
}

/// Resolve a `bin` entry to the absolute target a shim should launch,
/// mirroring upstream `create_shims` (`lib/install.ps1:182-189`):
/// `$dir\$target` (a file), then the entry as given (relative to the current
/// directory), then the command found on `PATH` (`Get-Command`). Every
/// candidate fails upstream with `abort "Can't shim '<target>': File doesn't
/// exist."`; hok reports the same failure through
/// [`Error::ShimTargetMissing`](crate::Error::ShimTargetMissing).
fn resolve_shim_target(
    shim: &Shim<'_>,
    apps_dir: &Path,
    pkg_name: &str,
    version_dir: &str,
) -> Fallible<String> {
    let real = Path::new(shim.real_name);
    let in_app = apps_dir.join(pkg_name).join(version_dir).join(real);

    let resolved = if in_app.is_file() {
        in_app
    } else if real.is_file() {
        // Upstream's `Test-Path $target`: relative to the process's current
        // directory.
        real.to_path_buf()
    } else if let Some(found) = resolve_in_path(shim.real_name) {
        found
    } else {
        return Err(crate::Error::ShimTargetMissing(shim.real_name.to_owned()));
    };

    // Every generated shim embeds an absolute target (upstream passes the
    // `Convert-Path` result around), so `..` segments from the manifest are
    // folded away here.
    let absolute = std::path::absolute(&resolved).unwrap_or(resolved);
    Ok(absolute.to_string_lossy().into_owned())
}

/// Put the shims directory on the persistent `PATH`, mirroring upstream
/// `shim()`'s `Add-Path $abs_shimdir -Global:$global` (`lib/core.ps1:951-952`).
///
/// The entry is only written (and reported) when it is not already there —
/// upstream's `Add-Path` does the same, so a package with several shims
/// reports the addition once.
fn persist_shims_dir(session: &Session, shims_dir: &Path) -> Fallible<()> {
    let scope = if session.is_global() {
        EnvScope::Global
    } else {
        EnvScope::User
    };
    let entries = [shims_dir.to_path_buf()];
    let added = internal::env::add_path("PATH", &entries, scope, false)?;
    crate::env::announce_path_additions(session, &added);
    Ok(())
}

/// The extensions [`resolve_in_path`] tries, in the host's resolution order.
///
/// `.ps1` comes first, then `%PATHEXT%` in its declared order, then the bare
/// name (see [`resolve_in_path`] for the measurements behind that order).
/// `%PATHEXT%` is normalized to lower-case bare extensions (leading `.`
/// stripped); when it is unset or empty the list falls back to
/// `exe;cmd;bat;ps1`.
fn path_extensions() -> Vec<String> {
    let raw = std::env::var_os("PATHEXT").unwrap_or_default();
    let mut extensions: Vec<String> = raw
        .to_string_lossy()
        .split(';')
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect();
    if extensions.is_empty() {
        extensions = ["exe", "cmd", "bat", "ps1"]
            .map(str::to_owned)
            .into_iter()
            .collect();
    }
    // `.ps1` is not a PATHEXT application but an ExternalScript, and an
    // ExternalScript outranks every application; move it (or add it) to the
    // front so `scoop-*.ps1` alias scripts stay discoverable on a host whose
    // `%PATHEXT%` does not mention `.ps1` (the usual case).
    extensions.retain(|ext| ext != "ps1");
    extensions.insert(0, "ps1".to_owned());
    extensions
}

/// Resolve a bare command name through `PATH`, mirroring how the host finds
/// external commands (upstream `Get-CommandPath`, `lib/core.ps1:512-517`).
///
/// This is hok's *simplified* stand-in for PowerShell's `Get-Command`. The
/// simplification is deliberate and measured:
///
/// - extensions follow [`path_extensions`] (`.ps1`, then `%PATHEXT%`, then the
///   bare name). Measured on Windows PowerShell 5.1 and pwsh 7: with
///   `both.exe`, `both.cmd` and `both.ps1` in one directory, `Get-Command
///   both` resolves to `both.ps1` (ExternalScript precedence); with `x` and
///   `x.exe`, to `x.exe` (a PATHEXT match beats an extension-less file); an
///   extension-less file alone is still found.
/// - PowerShell aliases and functions are not modelled — hok is a native
///   binary, not a PowerShell session, so it has neither to resolve.
/// - the current directory is not searched; `Get-Command` does not search it
///   either unless `.` is on `PATH`.
///
/// Returns the first existing candidate in `PATH` order.
pub(crate) fn resolve_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions = path_extensions();
    for dir in std::env::split_paths(&path) {
        for ext in &extensions {
            let candidate = dir.join(format!("{name}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

// ─── Shim inspection (`shim list` / `shim info`) ────────────────────────────

/// One shim's resolved metadata, mirroring upstream `Get-ShimInfo`
/// (`libexec/scoop-shim.ps1:68-81`). The CLI renders these as upstream's
/// Name | Source | Alternatives | IsGlobal | IsHidden table
/// (`supporting/formats/ScoopTypes.Format.ps1xml:34-62`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShimInfo {
    /// Shim name: the file name without its `.shim`/`.ps1` extension.
    pub name: String,
    /// The file the shim actually launches. Upstream derives it as
    /// `$ShimPath -replace 'shim$', 'exe'`, so a `.shim` metadata file maps to
    /// its `.exe` stub and every other shim maps to itself.
    pub path: PathBuf,
    /// Owning app name parsed out of the shim body, or the literal `External`
    /// when it cannot be derived (upstream's `-replace '^$', 'External'`).
    pub source: String,
    /// The source plus the owners of sibling `<shim>.*` alternatives, deduped
    /// and space-joined. Empty when the shim has no alternatives (upstream
    /// leaves the property unset in that case).
    pub alternatives: String,
    /// Whether this shim lives in the global shims directory.
    pub is_global: bool,
    /// Whether resolving the shim name through `PATH` does not reach this
    /// shim (upstream `IsHidden`).
    pub is_hidden: bool,
}

/// Build the [`ShimInfo`] for one shim file (a `.shim` metadata file or a
/// `.ps1` script shim), reusing the same owner parser as the
/// conflict/backup path so `shim list` and `warn_on_overwrite` cannot
/// disagree on who owns a shim.
pub fn shim_info(session: &Session, shim_path: &Path) -> ShimInfo {
    let global_shims = session.config().global_path().join("shims");

    let name = shim_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Upstream rewrites a trailing `shim` to `exe`; for `foo.shim` that is the
    // `.exe` stub, and for `foo.ps1` it is the `.ps1` file itself.
    let path = if shim_path.extension().is_some_and(|e| e == "shim") {
        shim_path.with_extension("exe")
    } else {
        shim_path.to_path_buf()
    };

    let source = shim_owner_package(shim_path).unwrap_or_else(|| "External".to_string());

    // Upstream: `Get-Item "$ShimPath.*" -Exclude '*.shim','*.cmd','*.ps1'`,
    // then each sibling's extension (`foo.shim.scoop` -> `scoop`); the source
    // is prepended last and the alternatives are deduped.
    let mut alternatives: Vec<String> = Vec::new();
    if let (Some(dir), Some(file_name)) = (
        shim_path.parent(),
        shim_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned()),
    ) && let Ok(entries) = std::fs::read_dir(dir)
    {
        let prefix = format!("{file_name}.");
        for entry in entries.flatten() {
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            if !entry_name.starts_with(&prefix) {
                continue;
            }
            let lower = entry_name.to_ascii_lowercase();
            if lower.ends_with(".shim") || lower.ends_with(".cmd") || lower.ends_with(".ps1") {
                continue;
            }
            if let Some((_, ext)) = entry_name.rsplit_once('.')
                && !ext.is_empty()
                && !alternatives.iter().any(|a| a == ext)
            {
                alternatives.push(ext.to_owned());
            }
        }
    }
    let alternatives = if alternatives.is_empty() {
        String::new()
    } else {
        alternatives.insert(0, source.clone());
        alternatives.join(" ")
    };

    let is_global = shim_path.starts_with(&global_shims);
    // PowerShell's `-eq` on paths is case-insensitive; a name `Get-Command`
    // cannot resolve is hidden too (upstream compares against `$null`).
    let is_hidden = match resolve_in_path(&name) {
        Some(found) => !found
            .to_string_lossy()
            .eq_ignore_ascii_case(&path.to_string_lossy()),
        None => true,
    };

    ShimInfo {
        name,
        path,
        source,
        alternatives,
        is_global,
        is_hidden,
    }
}

// ─── `.shim` metadata & `shim info` details ─────────────────────────────────

/// A parsed `.shim` metadata file, mirroring Scoop's `Read-ShimFile`
/// (`lib/shim.ps1`): repeated `args` lines accumulate, the last `path` wins,
/// and malformed content is recorded as a diagnostic instead of failing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShimFile {
    /// Target executable path, quotes included as written.
    pub path: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub elevate: bool,
    /// `(prefix, name, value)` in file order; `prefix` is `""`, `env:`,
    /// `env?:` or `env!:`.
    pub env: Vec<(String, String, String)>,
    /// `line N: message` — the shape Scoop renders as `Diagnostics`.
    pub diagnostics: Vec<String>,
}

/// Parse a `.shim` metadata file the way Scoop's `Read-ShimFile` does.
///
/// Missing/unreadable files parse as an empty [`ShimFile`]; callers decide
/// whether that is an error. Invalid UTF-8 is replaced rather than rejected,
/// because this path only feeds display, not execution.
pub fn read_shim_file(path: &Path) -> ShimFile {
    let Ok(bytes) = std::fs::read(path) else {
        return ShimFile::default();
    };
    let text = String::from_utf8_lossy(&bytes);
    parse_shim_text(&text)
}

fn parse_shim_text(text: &str) -> ShimFile {
    let mut shim = ShimFile::default();
    let mut path_line = 0;

    for (index, raw) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with("//")
        {
            continue;
        }

        // A key needs content before the first `=`; the value starts after it.
        let Some(equals) = line.find('=').filter(|at| *at > 0) else {
            shim.diagnostics
                .push(format!("line {line_no}: line has no key"));
            continue;
        };
        let key = line[..equals].trim();
        if key.is_empty() {
            shim.diagnostics
                .push(format!("line {line_no}: line has no key"));
            continue;
        }
        let value = line[equals + 1..].trim_start();

        match key.to_lowercase().as_str() {
            "path" => {
                if shim.path.is_some() {
                    shim.diagnostics
                        .push(format!("line {path_line}: a later path replaces this one"));
                }
                path_line = line_no;
                let unquoted = value.trim_matches('"');
                if unquoted.starts_with(['\\', '/']) {
                    shim.diagnostics
                        .push(format!("line {line_no}: path must not start with a slash"));
                }
                shim.path = Some(value.to_owned());
            }
            "args" => shim.args.push(value.to_owned()),
            "cwd" | "workdir" => shim.cwd = Some(value.to_owned()),
            "elevate" | "runas" => {
                shim.elevate = ["true", "1", "yes"]
                    .iter()
                    .any(|yes| value.eq_ignore_ascii_case(yes));
            }
            _ => {
                // `env?:NAME` / `env!:NAME` / `env:NAME` / bare `NAME`.
                let (prefix, name) = split_env_key(key);
                if name.is_empty() {
                    shim.diagnostics
                        .push(format!("line {line_no}: {key} names no variable"));
                    continue;
                }
                shim.env.push((prefix, name.to_owned(), value.to_owned()));
            }
        }
    }

    shim
}

/// Split an environment key into its prefix and variable name, following
/// Scoop's `Split-ShimEnvKey` (`^env([?!]?):(.*)$`).
///
/// The prefix is normalized to lower case (`env:`, `env?:`, `env!:`), as
/// Scoop's `Split-ShimEnvKey` hard-codes the `env` spelling.
fn split_env_key(key: &str) -> (String, &str) {
    let bytes = key.as_bytes();
    if bytes.len() >= 3 && bytes[..3].eq_ignore_ascii_case(b"env") {
        if bytes.len() >= 4 && bytes[3] == b':' {
            return ("env:".to_owned(), &key[4..]);
        }
        if bytes.len() >= 5 && matches!(bytes[3], b'?' | b'!') && bytes[4] == b':' {
            let prefix = if bytes[3] == b'?' { "env?:" } else { "env!:" };
            return (prefix.to_owned(), &key[5..]);
        }
    }
    // Bare key: `Name = value` is a default, like `env:Name`.
    (String::new(), key)
}

/// The body declaration shown by `shim info -v`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyInfo {
    /// `ProductVersion`, else `FileVersion`; `unknown` when the body declares
    /// neither.
    pub version: String,
    /// Capability flags from the body's `Features:` comment.
    pub features: Vec<String>,
    /// `bundled` for hok's own template, the configured template package's
    /// name, or `custom` for anything else.
    pub origin: String,
}

/// Everything `hok shim info` renders for one shim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShimDetails {
    pub info: ShimInfo,
    /// `Application` or `ExternalScript`, as Scoop's `Get-ShimInfo` labels it.
    pub shim_type: String,
    /// Resolved target (Scoop only re-resolves under `-v`).
    pub target: Option<String>,
    pub args: Option<String>,
    pub cwd: Option<String>,
    /// `None` for a `.ps1` script shim: upstream only reads elevation out of a
    /// `.shim` metadata file, so the property is absent there.
    pub elevate: Option<bool>,
    pub env: Option<String>,
    pub diagnostics: Option<String>,
    /// Present only for a verbose inspection.
    pub body: Option<BodyInfo>,
}

/// Build the full [`ShimDetails`] for one shim file.
///
/// `verbose` adds the body declaration and resolves `%~dp0` / `%ENV%` the way
/// Scoop's `Get-ShimInfo -Detailed` does.
pub fn shim_details(session: &Session, shim_path: &Path, verbose: bool) -> ShimDetails {
    let info = shim_info(session, shim_path);
    let is_script = shim_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"));
    let shim_type = if is_script {
        "ExternalScript"
    } else {
        "Application"
    }
    .to_owned();

    let shim = if is_script {
        ShimFile::default()
    } else {
        read_shim_file(shim_path)
    };

    // `.ps1` shims carry no metadata file, so the whole `if ($shim)` block —
    // Target/Args/Cwd/Elevate/Env/Diagnostics — is absent, as upstream's does.
    let mut target = shim.path.as_deref().map(strip_quotes);
    let mut args = (!shim.args.is_empty()).then(|| shim.args.join(" "));
    let mut cwd = shim.cwd.as_deref().map(strip_quotes);
    let mut env = (!shim.env.is_empty()).then(|| {
        shim.env
            .iter()
            .map(|(prefix, name, value)| format!("{prefix}{name} = {}", strip_quotes(value)))
            .collect::<Vec<_>>()
            .join("\n")
    });

    // Upstream's `-Detailed` block lives inside `if ($shim)`, so a `.ps1` shim
    // never reports a body.
    let body = (verbose && !is_script).then(|| {
        let body = body_info(session, &info.path);
        // Scoop re-resolves the displayed values only when the body announces
        // `expand` or `dp0`; older bodies leave the raw text alone.
        if body.features.iter().any(|f| f == "expand" || f == "dp0") {
            let target_dir = target.as_deref().and_then(|t| {
                let resolved = resolve_shim_value(t, shim_path.parent(), &body.features);
                target_dir_of(shim_path, &resolved)
            });
            if let Some(value) = shim.path.as_deref() {
                target = Some(resolve_shim_value(
                    value,
                    shim_path.parent(),
                    &body.features,
                ));
            }
            if !shim.args.is_empty() {
                args = Some(resolve_raw(
                    &shim.args.join(" "),
                    target_dir.as_deref(),
                    &body.features,
                ));
            }
            if let Some(value) = shim.cwd.as_deref() {
                cwd = Some(resolve_shim_value(
                    value,
                    target_dir.as_deref(),
                    &body.features,
                ));
            }
            if !shim.env.is_empty() {
                env = Some(
                    shim.env
                        .iter()
                        .map(|(prefix, name, value)| {
                            format!(
                                "{prefix}{name} = {}",
                                resolve_shim_value(value, target_dir.as_deref(), &body.features)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
        body
    });

    ShimDetails {
        info,
        shim_type,
        target,
        args,
        cwd,
        elevate: (!is_script).then_some(shim.elevate),
        env,
        diagnostics: (!shim.diagnostics.is_empty()).then(|| shim.diagnostics.join("; ")),
        body,
    }
}

/// Read the body declaration for a shim's executable.
fn body_info(session: &Session, exe: &Path) -> BodyInfo {
    let info = internal::pe::version_info(exe).unwrap_or_default();
    let features = info.features();
    BodyInfo {
        version: info.version().unwrap_or("unknown").to_owned(),
        origin: body_origin(session, exe),
        features,
    }
}

/// Classify a shim body: hok's embedded templates, the configured template
/// package, or a third-party replacement.
///
/// Upstream compares the body hash against the builtin body and the resolved
/// template (`Get-ShimBodyHash`), so a shim created from a template package is
/// reported under that package's name. `body_hash` zeroes the PE subsystem
/// field, so the flipped GUI copy of the embedded body also reports `bundled`.
fn body_origin(session: &Session, exe: &Path) -> String {
    let Some(hash) = internal::pe::body_hash(exe) else {
        return "custom".to_owned();
    };
    if hash == internal::pe::body_hash_bytes(HOK_SHIM_BYTES) {
        return "bundled".to_owned();
    }
    if let Some(template) = package_template(session, false)
        && internal::pe::body_hash(&template).is_some_and(|template| template == hash)
    {
        return session.config().shim().unwrap_or("custom").to_owned();
    }
    "custom".to_owned()
}

/// Strip one surrounding pair of double quotes, like Scoop's
/// `-replace '^"(.*)"$', '$1'`.
fn strip_quotes(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}

/// Resolve a displayed value: `%~dp0` (when the body declares `dp0`) then
/// `%ENV%` (when it declares `expand`).
fn resolve_shim_value(value: &str, dp0_dir: Option<&Path>, features: &[String]) -> String {
    let value = if features.iter().any(|f| f == "dp0") {
        replace_dp0(value, dp0_dir)
    } else {
        value.to_owned()
    };
    let value = if features.iter().any(|f| f == "expand") {
        expand_env(&value)
    } else {
        value
    };
    strip_quotes(&value)
}

/// Resolve a value with `%~dp0` only — Scoop's `-Raw` mode for `Args`, which
/// deliberately keeps `%ENV%` unexpanded (it is command-line text).
fn resolve_raw(value: &str, dp0_dir: Option<&Path>, features: &[String]) -> String {
    if features.iter().any(|f| f == "dp0") {
        replace_dp0(value, dp0_dir)
    } else {
        value.to_owned()
    }
}

/// Replace `%~dp0` (case-insensitively) with the directory plus a trailing
/// separator, as Scoop's `Resolve-ShimValue` does.
fn replace_dp0(value: &str, dir: Option<&Path>) -> String {
    let Some(dir) = dir else {
        return value.to_owned();
    };
    let replacement = format!("{}\\", dir.to_string_lossy().trim_end_matches('\\'));
    replace_case_insensitive(value, "%~dp0", &replacement)
}

/// Replace every case-insensitive occurrence of `needle` — the `.shim` syntax
/// treats its markers case-insensitively, and Rust's `str::replace` does not.
fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let lower = haystack.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    for (at, _) in lower.match_indices(needle) {
        out.push_str(&haystack[last..at]);
        out.push_str(replacement);
        last = at + needle.len();
    }
    out.push_str(&haystack[last..]);
    out
}

/// Expand `%NAME%` references; unknown names are preserved verbatim, matching
/// `ExpandEnvironmentStringsW`.
fn expand_env(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        // `%%` is a literal pair, not a (empty) variable name.
        if name.is_empty() {
            out.push_str("%%");
        } else if let Ok(found) = std::env::var(name) {
            out.push_str(&found);
        } else {
            out.push_str(&rest[start..start + end + 2]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The directory `%~dp0` denotes for `args`/`cwd`/env: the target's parent.
fn target_dir_of(shim_path: &Path, target: &str) -> Option<PathBuf> {
    let is_rooted = Path::new(target).is_absolute()
        || target.starts_with(['\\', '/'])
        || target.as_bytes().get(1).is_some_and(|colon| *colon == b':');
    let full = if is_rooted {
        PathBuf::from(target)
    } else {
        shim_path.parent()?.join(target)
    };
    // `GetFullPath` resolves `.`/`..` lexically; do the same so the displayed
    // directory matches what the shim would compute.
    lexical_normalize(&full).parent().map(Path::to_path_buf)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve the one shim file a `shim info`-style lookup should describe,
/// mirroring upstream `Get-ShimPath` (`libexec/scoop-shim.ps1:83-90`): the
/// `.shim` metadata file first, then a `.ps1` script shim. hok additionally
/// accepts the other variants it generates (`.exe`, `.cmd`, extension-less),
/// so a shim that only has those stays addressable.
///
/// Returns `None` when the name resolves to no shim in the session's scope.
pub fn shim_file(session: &Session, name: &str) -> Option<PathBuf> {
    let dir = session.shims_dir();
    [".shim", ".ps1", ".exe", ".cmd", ""]
        .iter()
        .map(|ext| dir.join(format!("{name}{ext}")))
        .find(|candidate| candidate.is_file())
}

/// Every shim in the requested scope: `global_only` lists the global shims
/// directory alone, otherwise local entries come first, then global ones; each
/// scope is sorted by file name so the rendered table is reproducible. Both
/// `.shim` metadata files and `.ps1` script shims are collected — upstream
/// globs `*.shim`/`*.ps1` and skips the local branch entirely under `-g`
/// (`libexec/scoop-shim.ps1:155-166`) — so a name with both variants yields two
/// entries, exactly as upstream's listing does.
///
/// # Errors
///
/// I/O errors will be returned if a shims directory exists but is not
/// readable.
pub fn list_shim_info(session: &Session, global_only: bool) -> Fallible<Vec<ShimInfo>> {
    let config = session.config();
    let dirs = if global_only {
        vec![config.global_path().join("shims")]
    } else {
        vec![
            config.root_path().join("shims"),
            config.global_path().join("shims"),
        ]
    };

    let mut infos = Vec::new();
    for dir in dirs {
        if !dir.exists() {
            continue;
        }
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e == "shim" || e == "ps1")
            })
            .collect();
        paths.sort();
        for path in paths {
            infos.push(shim_info(session, &path));
        }
    }

    Ok(infos)
}

/// Add a custom shim pointing at an arbitrary target
/// (`hok shim add <name> <target> [args...]`), mirroring Scoop's
/// `shim <path> <global> <name> <args>` (lib/install.ps1).
///
/// A bare target name (no path separator) is resolved through `PATH`
/// (upstream falls back from existing shims to `Get-Command`).
pub fn add_custom(session: &Session, name: &str, target: &str, args: &[String]) -> Fallible<()> {
    let shims_dir = session.shims_dir();
    internal::fs::ensure_dir(&shims_dir)?;

    let target = if target.contains(['/', '\\']) {
        target.to_owned()
    } else if let Some(found) = resolve_in_path(target) {
        found.to_string_lossy().into_owned()
    } else {
        target.to_owned()
    };

    // Absolutize relative targets (generated shims embed absolute paths,
    // matching upstream `Convert-Path`).
    let target_abs = std::path::absolute(&target)
        .unwrap_or_else(|_| PathBuf::from(&target))
        .to_string_lossy()
        .into_owned();

    // Upstream refuses to create a shim for a target that does not exist
    // (`libexec/scoop-shim.ps1:114-123`: `Test-Path $commandPath` guards the
    // `shim` call). The distinct error variant lets the CLI report Scoop's
    // exit code 3 instead of a generic failure.
    if !Path::new(&target_abs).exists() {
        return Err(crate::Error::ShimTargetMissing(target_abs));
    }

    let mut def = vec![target_abs.as_str(), name];
    def.extend(args.iter().map(String::as_str));
    let shim = Shim::new(def);

    // Upstream's `scoop shim add` goes through the same `shim()` helper, so
    // the shims dir reaches the persistent PATH here too.
    persist_shims_dir(session, &shims_dir)?;

    // Same generation as the package path: executable targets get the
    // native embedded shim, everything else the script-based shim files —
    // sharing [`write_shim`] so the dispatch cannot drift.
    write_shim(session, &shim, &target_abs, &shims_dir, name)?;
    Ok(())
}

/// Write a shim for a target, dispatching on the shim type: executable
/// targets get the native embedded stub ([`write_exe_shim`]); everything
/// else gets the script-based shim files from [`generate_shim_batches`],
/// each with the `warn_on_overwrite` treatment. Shared by the package
/// [`add`] path and the custom `hok shim add` command so the dispatch
/// cannot drift.
fn write_shim(
    session: &Session,
    shim: &Shim<'_>,
    target_abs: &str,
    shims_dir: &Path,
    owner: &str,
) -> Fallible<()> {
    match shim.ty {
        ShimType::Exe => write_exe_shim(session, shim, target_abs, shims_dir, owner),
        _ => {
            let batches = generate_shim_batches(shim, target_abs, shims_dir);
            for (path, content) in batches {
                let full_path = shims_dir.join(&path);
                // Every generated file gets the `warn_on_overwrite`
                // treatment, mirroring upstream's per-file calls
                // (`warn_on_overwrite "$shim.ps1"`, `"$shim.cmd"`,
                // `$shim`); same-package updates are overwritten silently.
                // (Upstream's `.exe` stub is the exception — handled
                // separately by `write_exe_shim`.)
                handle_existing_shim(session, &full_path, owner)?;
                std::fs::write(&full_path, content.as_bytes())?;

                if let Some(tx) = session.emitter() {
                    let name = full_path.file_name().unwrap().to_string_lossy().to_string();
                    let _ = tx.try_send(Event::PackageShimAddProgress(name));
                }
            }
            Ok(())
        }
    }
}

/// Generate shim files content for a given shim definition.
///
/// Returns a list of `(target_path, content)` pairs.
///
/// `target` is the *absolute* target path. Upstream Scoop embeds the
/// `Convert-Path` result (absolute) in every generated shim — `.cmd` wrappers
/// quote it directly and the `.ps1` shim keeps a `# <path>` comment — so hok
/// mirrors that instead of the previous `%~dp0`/`$PSScriptRoot` relative
/// forms. `shims_dir` is only needed for the `.ps1` shim's `Join-Path
/// $PSScriptRoot` resolution (same-drive) decision.
fn generate_shim_batches(shim: &Shim, target: &str, shims_dir: &Path) -> Vec<(PathBuf, String)> {
    let mut result = Vec::new();

    let arg_suffix = shim
        .args
        .as_ref()
        .map(|a| format!(" {}", a.join(" ")))
        .unwrap_or_default();
    let arg_str = shim.args.as_ref().map(|a| a.join(" ")).unwrap_or_default();

    match shim.ty {
        // Exe targets never reach this function — both callers (package
        // `add` and custom `shim add`) route executable targets through
        // [`write_exe_shim`] (embedded native stub + `.shim`).
        ShimType::Exe => unreachable!("Exe targets go through write_exe_shim"),
        ShimType::Batch => {
            // .cmd file: direct batch redirect (upstream bat/cmd branch)
            let content = format!("@rem {target}\r\n@\"{target}\"{arg_suffix} %*\r\n");
            result.push((PathBuf::from(format!("{}.cmd", shim.name)), content));

            // extension-less shim for Git Bash (upstream: `#!/bin/sh` +
            // MSYS2_ARG_CONV_EXCL redirect; LF only, no trailing newline)
            let sh_content = format!(
                "#!/bin/sh\n# {target}\nMSYS2_ARG_CONV_EXCL=/C cmd.exe /C \"{target}\"{arg_suffix} \"$@\""
            );
            result.push((PathBuf::from(shim.name.to_string()), sh_content));
        }
        ShimType::Bash => {
            // Upstream `else` branch (extension-less targets): the .cmd
            // wrapper routes the target through bash via wslpath/cygpath.
            let quoted_arg = if shim.args.is_none() {
                String::new()
            } else {
                format!("\"{arg_str}\"")
            };
            let cmd_content = format!(
                "@rem {target}\r\n@echo off\r\nbash -c \"command -v wslpath >/dev/null\"\r\nif %errorlevel% equ 0 (\r\n  bash \"$(wslpath -u '{target}')\" {quoted_arg} %*\r\n) else (\r\n  set args={quoted_arg} %*\r\n  setlocal enabledelayedexpansion\r\n  if not \"!args!\"==\"\" set args=!args:\"=\"\"!\r\n  bash -c \"$(cygpath -u '{target}') !args!\"\r\n)\r\n"
            );
            result.push((PathBuf::from(format!("{}.cmd", shim.name)), cmd_content));

            let sh_content = format!(
                "#!/bin/sh\n# {target}\nif [ $WSL_INTEROP ]\nthen\n  \"$(wslpath -u '{target}')\"{arg_suffix} \"$@\"\nelse\n  \"$(cygpath -u '{target}')\"{arg_suffix} \"$@\"\nfi"
            );
            result.push((PathBuf::from(shim.name.to_string()), sh_content));
        }
        ShimType::PowerShell => {
            // .ps1 shim: upstream writes `# <abs>` plus either
            // `$path = Join-Path $PSScriptRoot "<rel>"` (target on the same
            // drive as the shims dir) or an absolute `$path = "<abs>"`
            // assignment (across drives — `Resolve-Path -Relative` returns
            // a drive-qualified path there, matched by
            // `^(\\.\\)?\w:.*$`).
            let path_line = match internal::path::relative_to(shims_dir, Path::new(target)) {
                Some(rel) => format!(
                    "$path = Join-Path $PSScriptRoot \"{}\"",
                    rel.to_string_lossy()
                ),
                None => format!("$path = \"{target}\""),
            };
            let ps_content = format!(
                "# {target}\r\n{path_line}\r\nif ($MyInvocation.ExpectingInput) {{ $input | & $path {arg_str} @args }} else {{ & $path {arg_str} @args }}\r\nexit $LASTEXITCODE\r\n",
            );
            result.push((PathBuf::from(format!("{}.ps1", shim.name)), ps_content));

            // .cmd wrapper: batch that calls PowerShell with pwsh fallback,
            // pointing directly at the real target (upstream ps1 branch)
            let cmd_content = format!(
                "@rem {target}\r\n@echo off\r\nwhere /q pwsh.exe\r\nif %errorlevel% equ 0 (\r\n    pwsh -NoProfile -ExecutionPolicy Bypass -File \"{target}\"{arg_suffix} %*\r\n) else (\r\n    powershell -NoProfile -ExecutionPolicy Bypass -File \"{target}\"{arg_suffix} %*\r\n)\r\n",
            );
            result.push((PathBuf::from(format!("{}.cmd", shim.name)), cmd_content));

            // extension-less shim for Git Bash (upstream ps1 branch)
            let sh_content = format!(
                "#!/bin/sh\n# {target}\nif command -v pwsh.exe > /dev/null 2>&1; then\n    pwsh.exe -NoProfile -ExecutionPolicy Bypass -File \"{target}\"{arg_suffix} \"$@\"\nelse\n    powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{target}\"{arg_suffix} \"$@\"\nfi"
            );
            result.push((PathBuf::from(shim.name.to_string()), sh_content));
        }
        ShimType::Java => {
            // .cmd file: calls java -jar from the jar's directory
            // (upstream jar branch: pushd/popd so jars resolving relative
            // paths see their own directory as CWD)
            let parent = Path::new(target).parent().unwrap().to_string_lossy();
            let content = format!(
                "@rem {target}\r\n@pushd {parent}\r\n@java -jar \"{target}\"{arg_suffix} %*\r\n@popd\r\n"
            );
            result.push((PathBuf::from(format!("{}.cmd", shim.name)), content));

            let sh_content = format!(
                "#!/bin/sh\n# {target}\nif [ $WSL_INTEROP ]\nthen\n  cd $(wslpath -u '{parent}')\nelse\n  cd $(cygpath -u '{parent}')\nfi\njava.exe -jar \"{target}\"{arg_suffix} \"$@\""
            );
            result.push((PathBuf::from(shim.name.to_string()), sh_content));
        }
        ShimType::Python => {
            // .cmd file: calls python (upstream py branch)
            let content = format!("@rem {target}\r\n@python \"{target}\"{arg_suffix} %*\r\n");
            result.push((PathBuf::from(format!("{}.cmd", shim.name)), content));

            let sh_content =
                format!("#!/bin/sh\n# {target}\npython.exe \"{target}\"{arg_suffix} \"$@\"");
            result.push((PathBuf::from(shim.name.to_string()), sh_content));
        }
    }

    result
}

// ─── Removal & backup restoration ───────────────────────────────────────────

/// Remove shims for a package.
pub fn remove(session: &Session, package: &Package) -> Fallible<()> {
    assert!(package.is_installed());

    let shims_dir = session.shims_dir();

    if let Some(bins) = package.manifest().bin() {
        let pkg_name = package.name();
        let shims_dir_entries = shims_dir
            .read_dir()?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageShimRemoveStart);
        }

        for shim in bins.into_iter().filter(|d| !d.is_empty()).map(Shim::new) {
            let exts = match shim.ty {
                // Upstream rm_shim never removes the .exe stub directly: the
                // .shim metadata is the ownership carrier, and the stub is
                // removed only when the .shim had no backup to restore.
                ShimType::Exe => vec!["shim"],
                ShimType::PowerShell => vec!["cmd", "ps1", ""],
                _ => vec!["cmd", ""],
            };

            for ext in exts.into_iter() {
                remove_shim_variant(
                    session,
                    &shims_dir,
                    &shims_dir_entries,
                    shim.name,
                    ext,
                    Some(pkg_name),
                )?;
            }
        }

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageShimRemoveDone);
        }
    }

    Ok(())
}

/// Remove one shim variant (`{name}{ext}`) and restore the newest
/// `{name}.{ext}.{owner}` backup, mirroring upstream `rm_shim`. With
/// `owner` set (package remove), that owner's own backup is removed instead
/// of restored; without it (`shim rm`), any same-named backup is restored.
/// Returns whether any file was touched.
fn remove_shim_variant(
    session: &Session,
    shims_dir: &Path,
    entries: &[DirEntry],
    name: &str,
    ext: &str,
    owner: Option<&str>,
) -> Fallible<bool> {
    // Build the main file path: {name}.{ext}. The extension is appended
    // verbatim (matching `generate_shim_batches`), so a dotted name like
    // `foo.bar` yields `foo.bar.cmd`, never `foo.cmd` — removal must find
    // what `add` created.
    let shim_path = if ext.is_empty() {
        shims_dir.join(name)
    } else {
        shims_dir.join(format!("{}.{}", name, ext))
    };

    // Package remove: this package's own backup ({name}.{ext}.{owner})
    // is removed rather than restored.
    if let Some(owner) = owner {
        let alt_path = alt_filename(&shim_path, owner);
        if alt_path.exists() {
            if let Some(tx) = session.emitter() {
                let shim_name = alt_path.file_name().unwrap().to_string_lossy().to_string();
                let _ = tx.try_send(Event::PackageShimRemoveProgress(shim_name));
            }
            std::fs::remove_file(&alt_path)?;
            return Ok(true);
        }
    }

    if !shim_path.exists() {
        return Ok(false);
    }
    if let Some(tx) = session.emitter() {
        let shim_name = shim_path.file_name().unwrap().to_string_lossy().to_string();
        let _ = tx.try_send(Event::PackageShimRemoveProgress(shim_name));
    }
    std::fs::remove_file(&shim_path)?;

    // Restore the backup from another package, if any: matches
    // `{fname}.{owner}` backups, excluding the main shim variants
    // (`.shim`/`.cmd`/`.ps1` are handled by their own loop iterations —
    // upstream `rm_shim` excludes them with `-Exclude`).
    let fname = shim_path.file_name().unwrap().to_str().unwrap();
    let mut alt_shims = entries
        .iter()
        .flat_map(|entry| {
            let path = entry.path();
            let entry_name = path.file_name().unwrap().to_str().unwrap();
            if entry_name.starts_with(fname)
                && entry_name != fname
                && !is_main_shim_variant(fname, entry_name)
            {
                Some(entry)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    if alt_shims.is_empty() {
        // Upstream: when the removed `.shim` had no backup to restore, its
        // `.exe` stub is orphaned — remove it too.
        if ext == "shim" {
            let exe_path = shims_dir.join(format!("{name}.exe"));
            if exe_path.exists() {
                if let Some(tx) = session.emitter() {
                    let exe_name = exe_path.file_name().unwrap().to_string_lossy().to_string();
                    let _ = tx.try_send(Event::PackageShimRemoveProgress(exe_name));
                }
                std::fs::remove_file(&exe_path)?;
            }
        }
        return Ok(true);
    }

    // Sort by modified time, so the latest backup wins when there are
    // multiple alter shims for the same shim.
    if alt_shims.len() > 1 {
        alt_shims.sort_by_key(|de| {
            // Unreadable metadata must not panic a production path; treat
            // as the oldest.
            std::cmp::Reverse(
                de.metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH),
            )
        });
    }

    let alt_shim = alt_shims.first().unwrap();
    let alt_old_path = alt_shim.path();
    let alt_new_path = alt_old_path.with_file_name(fname);
    std::fs::rename(&alt_old_path, &alt_new_path)?;
    Ok(true)
}

/// Remove a shim by name (`hok shim rm <name>`), mirroring Scoop's
/// `rm_shim` (lib/install.ps1): the main shim files are removed and, when
/// a same-named backup created by another package's conflict exists, the
/// newest one is restored. Returns whether anything was removed.
pub fn remove_by_name(session: &Session, name: &str) -> Fallible<bool> {
    let shims_dir = session.shims_dir();
    if !shims_dir.exists() {
        return Ok(false);
    }
    let entries = shims_dir
        .read_dir()?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    let mut removed = false;

    // Every variant upstream creates for a shim: extension-less (Bash),
    // `.cmd`, `.ps1`, and the `.shim` metadata (the ownership carrier).
    // Shared with the package [`remove`] path via [`remove_shim_variant`];
    // extensions are passed without the dot, matching `remove`'s list.
    for ext in ["", "cmd", "ps1", "shim"] {
        removed |= remove_shim_variant(session, &shims_dir, &entries, name, ext, None)?;
    }

    Ok(removed)
}

// ─── `shim update` / `shim alter` ───────────────────────────────────────────

/// Result of refreshing one scope's shim stubs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateReport {
    /// How many shims actually got a fresh stub.
    pub updated: usize,
    /// Shims whose stub could not be replaced — typically because the program
    /// is running.
    pub skipped: Vec<String>,
}

/// Refresh every shim in the local scope, plus the global one when elevated —
/// upstream's `Update-ShimInstance` with no `-Global` argument.
///
/// The session's scope flag is restored afterwards, so a hook cannot leave the
/// caller pointed at another root.
pub fn refresh_all_shims(session: &Session) -> Fallible<UpdateReport> {
    let was_global = session.is_global();
    let scopes: &[bool] = if session.is_admin() {
        &[false, true]
    } else {
        &[false]
    };
    let mut combined = UpdateReport::default();
    for &scope in scopes {
        session.set_global(scope);
        match update_shims(session, &[]) {
            Ok(report) => {
                combined.updated += report.updated;
                combined.skipped.extend(report.skipped);
            }
            Err(err) => {
                session.set_global(was_global);
                return Err(err);
            }
        }
    }
    session.set_global(was_global);
    Ok(combined)
}

/// The body bytes for a new or refreshed shim.
///
/// Prefers the configured template package's `shim.exe`, falling back to the
/// embedded body, then flips the PE subsystem to match the target (upstream's
/// `Set-PESubsystem`): one body serves both variants.
fn template_body(session: &Session, gui: bool) -> Vec<u8> {
    body_with_subsystem(package_template(session, true).as_deref(), gui)
}

/// Read the template package's body (or fall back to the embedded one) and flip
/// its PE subsystem to the target's.
fn body_with_subsystem(template: Option<&Path>, gui: bool) -> Vec<u8> {
    let mut bytes = template
        .and_then(|template| std::fs::read(template).ok())
        .unwrap_or_else(|| HOK_SHIM_BYTES.to_vec());
    internal::pe::set_subsystem(&mut bytes, if gui { 2 } else { 3 });
    bytes
}

/// Resolve the configured template package's `shim.exe`, warning once per
/// source about a fallback — upstream's `Get-ShimTemplate` + `Get-ShimTemplate`
/// warnings.
fn package_template(session: &Session, announce: bool) -> Option<PathBuf> {
    let config = session.config();
    let source = config.shim()?.trim();
    if source.is_empty() {
        return None;
    }

    // The package is looked up in the local scope first, then global
    // (upstream's `foreach ($scope in $false, $true)`).
    for root in [config.root_path(), config.global_path()] {
        let template = root
            .join("apps")
            .join(source)
            .join("current")
            .join("shim.exe");
        if !template.is_file() {
            continue;
        }
        if internal::pe::machine(&template) == internal::pe::machine_of_bytes(HOK_SHIM_BYTES) {
            return Some(template);
        }
        if announce {
            warn_once(session, source, || {
                hok_i18n::t!("cmd.shim_template_arch", source = source)
            });
        }
        return None;
    }

    if announce {
        let installed = [config.root_path(), config.global_path()]
            .iter()
            .any(|root| root.join("apps").join(source).is_dir());
        warn_once(session, source, || {
            if installed {
                hok_i18n::t!("cmd.shim_template_not_package", source = source)
            } else {
                hok_i18n::t!("cmd.shim_template_not_installed", source = source)
            }
        });
    }
    None
}

/// Emit `message` once per template source in this process.
fn warn_once(session: &Session, source: &str, message: impl FnOnce() -> String) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let inserted = warned
        .lock()
        .map(|mut warned| warned.insert(source.to_ascii_lowercase()))
        .unwrap_or(false);
    if inserted {
        session.output().warn(message());
    }
}

/// Refresh the `.exe` stub of every shim in the session's scope from the
/// embedded body, mirroring Scoop's `Update-ShimInstance`.
///
/// `names` filters by shim base name; an empty slice refreshes every shim that
/// has a `.shim` metadata file. The stub variant follows the *target's* PE
/// subsystem, so a GUI program keeps its windowless shim. A stub locked by a
/// running process is set aside as `{name}.exe.{ticks}.oldshim` and retried,
/// exactly like upstream; when the retry fails it is reported in
/// [`UpdateReport::skipped`] and restored.
pub fn update_shims(session: &Session, names: &[String]) -> Fallible<UpdateReport> {
    // Upstream resolves the template before looking at the directory
    // (`Get-ShimTemplate` runs before `Test-Path $shimDir`), so a broken
    // `shim` setting warns even when there is nothing to update.
    let template = package_template(session, true);
    let shims_dir = session.shims_dir();
    if !shims_dir.is_dir() {
        return Ok(UpdateReport::default());
    }

    let mut metas = shim_metadata_files(&shims_dir)?;
    if !names.is_empty() {
        metas.retain(|meta| {
            meta.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| names.iter().any(|name| name.eq_ignore_ascii_case(stem)))
        });
    }

    // Old Scoop builds stored `\Sysnative\` in shims; it only resolves for
    // 32-bit callers, so upstream rewrites it to the real System32 path during
    // an update. Alternatives (`{name}.shim.{app}`) carry the same text.
    for meta in &metas {
        for path in shim_alternatives(&shims_dir, meta)? {
            let _ = migrate_sysnative(&path);
        }
    }

    // A crashed earlier run can leave a stub aside; it is safe to drop.
    for entry in std::fs::read_dir(&shims_dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".oldshim") {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    let mut report = UpdateReport::default();
    for meta in metas {
        let Some(name) = meta.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let dest = shims_dir.join(format!("{name}.exe"));
        // A `.ps1`/Bash-only shim has no stub to refresh.
        if !dest.is_file() {
            continue;
        }
        let gui = read_shim_file(&meta)
            .path
            .as_deref()
            .map(strip_quotes)
            .and_then(|target| shim_target_path(&shims_dir, &target))
            .map(|target| internal::pe::is_gui(&target))
            // An unreadable target keeps the stub's current flavour, like
            // upstream's `Get-PESubsystem` fallback.
            .unwrap_or_else(|| internal::pe::is_gui(&dest));
        let body = body_with_subsystem(template.as_deref(), gui);
        match replace_stub(&dest, &body) {
            Ok(()) => report.updated += 1,
            Err(_) => report.skipped.push(name.to_owned()),
        }
    }

    Ok(report)
}

/// What `shim alter` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlterOutcome {
    /// The selected source is already the active one.
    Unchanged { source: String },
    /// `new_app` now provides the shim.
    Switched { source: String, new_app: String },
}

/// Switch a shim to another provider, mirroring Scoop's `alter` subcommand.
///
/// Every variant upstream renames (`.shim`, `.cmd`, `.ps1`, extension-less) is
/// swapped: the current file becomes `.{source}` and the `.{new_app}` backup
/// takes its place.
pub fn alter_shim(session: &Session, shim_path: &Path, new_app: &str) -> Fallible<AlterOutcome> {
    let source = shim_info(session, shim_path).source;
    if source.eq_ignore_ascii_case(new_app) {
        return Ok(AlterOutcome::Unchanged { source });
    }
    let Some(parent) = shim_path.parent() else {
        return Ok(AlterOutcome::Unchanged { source });
    };
    let Some(stem) = shim_path.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(AlterOutcome::Unchanged { source });
    };
    let base = parent.join(stem);

    for ext in ["", "shim", "cmd", "ps1"] {
        let old = if ext.is_empty() {
            base.clone()
        } else {
            base.with_extension(ext)
        };
        if !old.is_file() {
            continue;
        }
        let backup = PathBuf::from(format!("{}.{source}", old.display()));
        let replacement = PathBuf::from(format!("{}.{new_app}", old.display()));
        // `Rename-Item -Force`: an existing backup for the current source is
        // replaced rather than making the rename fail.
        if backup.exists() {
            std::fs::remove_file(&backup)?;
        }
        std::fs::rename(&old, &backup)?;
        if replacement.is_file() {
            std::fs::rename(&replacement, &old)?;
        }
    }

    Ok(AlterOutcome::Switched {
        source,
        new_app: new_app.to_owned(),
    })
}

/// Every `*.shim` metadata file in a shims directory, sorted for a stable
/// update order.
fn shim_metadata_files(dir: &Path) -> Fallible<Vec<PathBuf>> {
    let mut metas = std::fs::read_dir(dir)?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("shim"))
        })
        .collect::<Vec<_>>();
    metas.sort();
    Ok(metas)
}

/// A `.shim` metadata file plus its saved alternatives (`{name}.shim.{app}`).
fn shim_alternatives(dir: &Path, meta: &Path) -> Fallible<Vec<PathBuf>> {
    let mut paths = vec![meta.to_path_buf()];
    let Some(file_name) = meta.file_name().and_then(|name| name.to_str()) else {
        return Ok(paths);
    };
    let prefix = format!("{file_name}.");
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) {
            paths.push(dir.join(name));
        }
    }
    Ok(paths)
}

/// Rewrite `\Sysnative\` in a shim's first line to the real System32 path,
/// preserving the file's timestamp (the newest alternative wins in `alter`).
fn migrate_sysnative(path: &Path) -> Fallible<()> {
    let text = std::fs::read_to_string(path)?;
    let (first, rest) = match text.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (text.as_str(), None),
    };
    let needle = "\\sysnative\\";
    if !first.to_ascii_lowercase().contains(needle) {
        return Ok(());
    }
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let rewritten = replace_case_insensitive(first, needle, &format!("{system_root}\\System32\\"));
    let rewritten = match rest {
        Some(rest) => format!("{rewritten}\n{rest}"),
        None => rewritten,
    };
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok();
    std::fs::write(path, rewritten.as_bytes())?;
    if let Some(modified) = modified {
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        let _ = file.set_times(std::fs::FileTimes::new().set_modified(modified));
    }
    Ok(())
}

/// Replace a stub, moving it aside when it is locked by a running process.
fn replace_stub(dest: &Path, body: &[u8]) -> std::io::Result<()> {
    if std::fs::write(dest, body).is_ok() {
        return Ok(());
    }
    let file_name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ticks = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let aside = dest.with_file_name(format!("{file_name}.{ticks}.oldshim"));
    std::fs::rename(dest, &aside)?;
    match std::fs::write(dest, body) {
        Ok(()) => Ok(()),
        Err(err) => {
            // Put the original back rather than leaving the shim missing.
            let _ = std::fs::rename(&aside, dest);
            Err(err)
        }
    }
}

/// Resolve a `.shim` target against the shims directory; absolute paths and
/// `~\..\` relatives both work.
fn shim_target_path(shims_dir: &Path, target: &str) -> Option<PathBuf> {
    let rooted = Path::new(target).is_absolute()
        || target.starts_with(['\\', '/'])
        || target.as_bytes().get(1).is_some_and(|colon| *colon == b':');
    Some(if rooted {
        PathBuf::from(target)
    } else {
        shims_dir.join(target)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use crate::package::manifest::Manifest;
    use crate::package::{InstallState, InstallStateInstalled, Package};
    use crate::test_utils;

    /// Build a package whose manifest declares a single `bin` entry.
    fn make_package(name: &str, bin: &str) -> Package {
        let json = format!(
            r#"{{"version": "1.0.0", "homepage": "https://example.com", "license": "MIT", "bin": {}}}"#,
            bin
        );
        Package::from(name, "test", Manifest::from_json(name, &json).unwrap())
    }

    fn mark_installed(pkg: &Package) {
        pkg.fill_install_state(InstallState::Installed(InstallStateInstalled {
            version: "1.0.0".into(),
            bucket: Some("test".into()),
            arch: "64bit".into(),
            held: false,
            url: None,
        }));
    }

    /// [`add`] with the manifest's `bin` targets materialized on disk first:
    /// [`resolve_shim_target`] mirrors upstream `create_shims`' existence
    /// check, so a test that only cares about the generated shim files must
    /// create the files the shims point at.
    fn add_with_targets(root: &Path, session: &Session, pkg: &Package) -> Fallible<()> {
        let version = pkg.effective_version();
        let dir_name = session.current_dir_name(&version);
        if let Some(bins) = pkg.manifest().bin() {
            for def in bins.into_iter().filter(|def| !def.is_empty()) {
                let shim = Shim::new(def);
                let path = root
                    .join("apps")
                    .join(pkg.name())
                    .join(dir_name)
                    .join(shim.real_name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(&path, "x").unwrap();
            }
        }
        add(session, pkg)
    }

    fn conflict_count(rx: &mut tokio::sync::mpsc::Receiver<Event>) -> usize {
        let mut count = 0;
        while let Ok(e) = rx.try_recv() {
            if matches!(e, Event::PackageShimConflict(_)) {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn test_owner_from_content() {
        // hok relative .shim metadata
        assert_eq!(
            owner_from_content(r#"path = "~\..\apps\git\current\usr\bin\bash.exe""#),
            Some("git".into())
        );
        // upstream absolute .shim metadata
        assert_eq!(
            owner_from_content(r#"path = "C:\Users\me\scoop\apps\python\current\python.exe""#),
            Some("python".into())
        );
        // upstream .cmd comment line
        assert_eq!(
            owner_from_content("@rem C:\\Users\\me\\scoop\\apps\\git\\current\\bin\\git.exe"),
            Some("git".into())
        );
        // hok PowerShell shim body
        assert_eq!(
            owner_from_content(
                "if ($MyInvocation.ExpectingInput) { $input | & \"$PSScriptRoot\\..\\apps\\python\\current\\Scripts\\foo.ps1\"  @args }"
            ),
            Some("python".into())
        );
        // case-insensitive `apps` marker; owner returned lowercased
        assert_eq!(
            owner_from_content(r#"path = "~\..\APPS\Git\current\bin\git.exe""#),
            Some("git".into())
        );
        // a scoop root nested under an `apps` dir must not misattribute
        assert_eq!(
            owner_from_content(r#"path = "D:\apps\scoop\apps\git\current\bin\git.exe""#),
            Some("git".into())
        );
        // version dir may be a version number
        assert_eq!(
            owner_from_content(r#"path = "~\..\apps\git\2.44.0\bin\git.exe""#),
            Some("git".into())
        );
        // no `apps` segment at all
        assert_eq!(owner_from_content("not a shim at all"), None);
        // `apps` with no version dir after the candidate package
        assert_eq!(owner_from_content(r#"path = "~\..\apps\python\""#), None);
    }

    /// `shim_info` mirrors upstream `Get-ShimInfo`: the source comes from the
    /// shim body, the alternatives from sibling backups, and a `.shim`
    /// metadata file resolves to its `.exe` stub.
    #[test]
    fn shim_info_matches_upstream_shape() {
        let root = test_utils::tmpdir("shim_info_shape");
        let session = test_utils::test_session(&root);
        let shims = root.join("shims");
        std::fs::create_dir_all(&shims).unwrap();

        let shim_path = shims.join("git.shim");
        std::fs::write(&shim_path, r#"path = "C:\scoop\apps\git\current\git.exe""#).unwrap();
        // A backup left by another package (`warn_on_overwrite` writes
        // `$shim.$shim_app`), which upstream reports as an alternative.
        std::fs::write(shims.join("git.shim.scoop"), b"x").unwrap();

        let info = shim_info(&session, &shim_path);
        assert_eq!(info.name, "git");
        assert_eq!(info.path, shims.join("git.exe"));
        assert_eq!(info.source, "git");
        assert_eq!(info.alternatives, "git scoop");
        assert!(!info.is_global);

        // A `.ps1` shim maps to itself; with no siblings the alternatives
        // property stays unset (empty), as upstream leaves it.
        let bare = shims.join("bare.ps1");
        std::fs::write(&bare, "# C:\\scoop\\apps\\bare\\current\\x.ps1\n").unwrap();
        let info = shim_info(&session, &bare);
        assert_eq!(info.name, "bare");
        assert_eq!(info.path, bare);
        assert_eq!(info.source, "bare");
        assert_eq!(info.alternatives, "");

        // An unparseable shim body falls back to the literal `External`.
        let ext = shims.join("ext.shim");
        std::fs::write(&ext, "nothing here").unwrap();
        assert_eq!(shim_info(&session, &ext).source, "External");
    }

    /// `list_shim_info` enumerates `.shim` and `.ps1` files, sorted per scope,
    /// and skips `.cmd` wrappers (they pair with the shims already listed).
    #[test]
    fn list_shim_info_lists_shim_and_ps1_files() {
        let root = test_utils::tmpdir("shim_info_list");
        let session = test_utils::test_session(&root);
        let shims = root.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("b.shim"), "x").unwrap();
        std::fs::write(shims.join("a.ps1"), "x").unwrap();
        std::fs::write(shims.join("a.cmd"), "x").unwrap();

        let infos = list_shim_info(&session, false).unwrap();
        let names = infos.iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        assert_eq!(names, ["a", "b"]);
    }

    /// Without `-g` both scopes are listed; `-g` skips the local directory
    /// entirely, like upstream (`libexec/scoop-shim.ps1:155-166`).
    #[test]
    fn list_shim_info_honors_the_global_scope() {
        let root = test_utils::tmpdir("shim_info_scope");
        // Pin the global root inside the test root: the default global path is
        // a real machine directory that a test must not write to.
        let escape = |path: &std::path::Path| path.to_string_lossy().replace('\\', "\\\\");
        let config_path = root.join("hok-global.json");
        std::fs::write(
            &config_path,
            format!(
                r#"{{"root_path": "{}", "global_path": "{}", "cache_path": "{}"}}"#,
                escape(&root),
                escape(&root.join("global")),
                escape(&root.join("cache")),
            ),
        )
        .unwrap();
        let session = crate::Session::new_with(&config_path).unwrap();

        let local = root.join("shims");
        let global = root.join("global").join("shims");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(local.join("localone.shim"), "x").unwrap();
        std::fs::write(global.join("globalone.shim"), "x").unwrap();

        let names = |global_only| {
            list_shim_info(&session, global_only)
                .unwrap()
                .iter()
                .map(|i| i.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), ["localone", "globalone"]);
        assert_eq!(names(true), ["globalone"]);
    }

    /// `shim_file` prefers the `.shim` metadata (where the owner is recorded)
    /// over the `.exe` stub, and is `None` for a name with no shim at all.
    #[test]
    fn shim_file_prefers_metadata_over_the_stub() {
        let root = test_utils::tmpdir("shim_file_pick");
        let session = test_utils::test_session(&root);
        let shims = root.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("tool.exe"), b"MZ").unwrap();
        std::fs::write(shims.join("tool.shim"), "path = \"x\"").unwrap();

        assert_eq!(shim_file(&session, "tool"), Some(shims.join("tool.shim")));

        std::fs::remove_file(shims.join("tool.shim")).unwrap();
        // Without the metadata file the `.exe` stub is the next candidate.
        assert_eq!(shim_file(&session, "tool"), Some(shims.join("tool.exe")));
        assert_eq!(shim_file(&session, "ghost"), None);
    }

    #[test]
    fn test_add_exe_shim_creates_files() {
        let root = test_utils::tmpdir("shim_add_basic");
        let session = test_utils::test_session(&root);
        let pkg = make_package("foo", r#"[["main.exe", "foo"]]"#);

        add_with_targets(&root, &session, &pkg).unwrap();

        let shims = root.join("shims");
        assert!(shims.join("foo.exe").exists(), "stub missing");
        let meta = std::fs::read_to_string(shims.join("foo.shim")).unwrap();
        assert!(
            meta.contains(r"apps\foo\current\main.exe"),
            "unexpected meta: {meta}"
        );
        // upstream writes an *absolute* path (`path = \"$resolved_path\"`)
        let root_abs = root.to_string_lossy().to_string();
        assert!(
            meta.starts_with(&format!("path = \"{root_abs}\\")),
            "meta must embed an absolute path: {meta}"
        );
    }

    /// The embedded body with the GUI subsystem patched in.
    fn gui_body() -> Vec<u8> {
        let mut bytes = HOK_SHIM_BYTES.to_vec();
        internal::pe::set_subsystem(&mut bytes, 2);
        bytes
    }

    /// The GUI shim hok writes is the embedded console body with only the PE
    /// `Subsystem` field flipped (upstream's `Set-PESubsystem`), so one build
    /// serves both variants.
    #[test]
    fn gui_stub_is_the_console_body_with_the_subsystem_flipped() {
        let gui = gui_body();
        assert_eq!(gui.len(), HOK_SHIM_BYTES.len());
        let root = test_utils::tmpdir("shim_gui_body");
        let path = root.join("gui.exe");
        std::fs::write(&path, &gui).unwrap();
        assert!(
            internal::pe::is_gui(&path),
            "GUI stub must be GUI-subsystem"
        );
        assert_eq!(
            internal::pe::body_hash(&path).unwrap(),
            internal::pe::body_hash_bytes(HOK_SHIM_BYTES)
        );
        // Console (3) → GUI (2) changes the low byte of the field only.
        let pe_off = u32::from_le_bytes([
            HOK_SHIM_BYTES[0x3C],
            HOK_SHIM_BYTES[0x3D],
            HOK_SHIM_BYTES[0x3E],
            HOK_SHIM_BYTES[0x3F],
        ]) as usize;
        let differing: Vec<usize> = (0..gui.len())
            .filter(|&at| gui[at] != HOK_SHIM_BYTES[at])
            .collect();
        assert_eq!(
            differing,
            [pe_off + 0x5C],
            "only the subsystem field differs"
        );
    }

    #[test]
    fn test_add_exe_shim_picks_variant_by_subsystem() {
        // GUI target (PE subsystem 2) → GUI-subsystem shim variant: no
        // console window on double-click, shell does not wait.
        let root = test_utils::tmpdir("shim_variant_gui");
        let session = test_utils::test_session(&root);
        test_utils::write_fake_pe(
            &root.join("apps/foo/current/main.exe"),
            2, // IMAGE_SUBSYSTEM_WINDOWS_GUI
        );
        add(&session, &make_package("foo", r#"[["main.exe", "foo"]]"#)).unwrap();
        let stub = std::fs::read(root.join("shims/foo.exe")).unwrap();
        assert_eq!(stub, gui_body(), "GUI target must get the GUI shim");

        // Console target (PE subsystem 3) → console shim variant: the shell
        // waits, so interactive children keep working.
        let root = test_utils::tmpdir("shim_variant_console");
        let session = test_utils::test_session(&root);
        test_utils::write_fake_pe(
            &root.join("apps/foo/current/main.exe"),
            3, // IMAGE_SUBSYSTEM_WINDOWS_CUI
        );
        add(&session, &make_package("foo", r#"[["main.exe", "foo"]]"#)).unwrap();
        let stub = std::fs::read(root.join("shims/foo.exe")).unwrap();
        assert_eq!(
            stub, HOK_SHIM_BYTES,
            "console target must get the console shim"
        );

        // Unreadable target (exists, but not a PE) → console fallback
        // (conservative: interactive children keep working at the cost of a
        // flash when double-clicked).
        let root = test_utils::tmpdir("shim_variant_missing");
        let session = test_utils::test_session(&root);
        let unreadable = root.join("apps/foo/current/main.exe");
        std::fs::create_dir_all(unreadable.parent().unwrap()).unwrap();
        std::fs::write(&unreadable, "not a PE").unwrap();
        add(&session, &make_package("foo", r#"[["main.exe", "foo"]]"#)).unwrap();
        let stub = std::fs::read(root.join("shims/foo.exe")).unwrap();
        assert_eq!(
            stub, HOK_SHIM_BYTES,
            "unreadable target must default to console shim"
        );
    }

    #[test]
    fn test_add_exe_shim_args_line_only_when_args_present() {
        // A two-element bin (`[path, name]`) must not emit an empty
        // `args = ""` line (upstream: `if ($arg) { ... }` skips it); a bin
        // with args writes one `args = <element>` line per argument.
        let root = test_utils::tmpdir("shim_args_line");
        let session = test_utils::test_session(&root);

        add_with_targets(
            &root,
            &session,
            &make_package("foo", r#"[["main.exe", "foo"]]"#),
        )
        .unwrap();
        let meta = std::fs::read_to_string(root.join("shims/foo.shim")).unwrap();
        assert!(
            !meta.lines().any(|l| l.starts_with("args")),
            "no args line expected: {meta}"
        );

        add_with_targets(
            &root,
            &session,
            &make_package("bar", r#"[["main.exe", "bar", "--version"]]"#),
        )
        .unwrap();
        let meta2 = std::fs::read_to_string(root.join("shims/bar.shim")).unwrap();
        assert!(
            meta2.contains("args = --version"),
            "args line expected: {meta2}"
        );
    }

    #[test]
    fn test_add_script_shim_embeds_absolute_paths() {
        // Script shims (.ps1 target) must follow upstream exactly: `.cmd`
        // wrappers quote the absolute target, `.ps1` shims keep a `# <abs>`
        // comment plus a `Join-Path $PSScriptRoot` line (same drive), and an
        // extension-less Git Bash shim is emitted.
        let root = test_utils::tmpdir("shim_abs_paths");
        let session = test_utils::test_session(&root);
        let pkg = make_package("foo", r#"[["tool.ps1", "tool"]]"#);

        add_with_targets(&root, &session, &pkg).unwrap();

        let shims = root.join("shims");
        let target = format!("{}\\apps\\foo\\current\\tool.ps1", root.to_string_lossy());

        // .cmd wrapper carries the absolute path in `@rem` and `-File`
        let cmd = std::fs::read_to_string(shims.join("tool.cmd")).unwrap();
        assert!(
            cmd.starts_with(&format!("@rem {target}")),
            "cmd must carry the absolute path: {cmd}"
        );
        assert!(
            cmd.contains(&format!("-File \"{target}\"")),
            "cmd must call the absolute target: {cmd}"
        );

        // .ps1 shim uses Join-Path $PSScriptRoot (same drive) + `# <abs>`
        let ps1 = std::fs::read_to_string(shims.join("tool.ps1")).unwrap();
        assert!(
            ps1.contains(r#"$path = Join-Path $PSScriptRoot "..\apps\foo\current\tool.ps1""#),
            "ps1 must use Join-Path on the same drive: {ps1}"
        );
        assert!(
            ps1.starts_with(&format!("# {target}")),
            "ps1 must keep the absolute comment: {ps1}"
        );

        // extension-less shim for Git Bash
        let sh = std::fs::read_to_string(shims.join("tool")).unwrap();
        assert!(sh.starts_with("#!/bin/sh"), "sh shim missing: {sh}");
    }

    #[test]
    fn test_empty_bin_def_does_not_panic() {
        // `bin: [[]]` — an empty shim definition must never panic
        // (deserialize_bin drops the empty tuple; add() also filters
        // defensively). No shim is created for it.
        let root = test_utils::tmpdir("shim_empty_def");
        let session = test_utils::test_session(&root);
        let pkg = make_package("foo", r#"[[]]"#);

        add(&session, &pkg).unwrap();

        let shims = root.join("shims");
        assert!(
            !shims.join("foo.exe").exists(),
            "no shim should be created for an empty bin def"
        );
    }

    #[test]
    fn test_add_same_package_update_overwrites_silently() {
        let root = test_utils::tmpdir("shim_add_update");
        let session = test_utils::test_session(&root);
        let mut rx = session.event_bus().receiver().unwrap();
        let pkg = make_package("foo", r#"[["main.exe", "foo"]]"#);

        add_with_targets(&root, &session, &pkg).unwrap();
        add_with_targets(&root, &session, &pkg).unwrap(); // update: same package

        let shims = root.join("shims");
        assert!(shims.join("foo.shim").exists());
        // no backup was created, no conflict was warned
        assert!(!shims.join("foo.shim.foo").exists());
        assert_eq!(conflict_count(&mut rx), 0);
    }

    #[test]
    fn test_add_other_package_renames_and_warns() {
        let root = test_utils::tmpdir("shim_add_conflict");
        let session = test_utils::test_session(&root);
        let mut rx = session.event_bus().receiver().unwrap();
        add_with_targets(
            &root,
            &session,
            &make_package("git", r#"[["git.exe", "git"]]"#),
        )
        .unwrap();
        add_with_targets(
            &root,
            &session,
            &make_package("bgit", r#"[["bgit.exe", "git"]]"#),
        )
        .unwrap();

        let shims = root.join("shims");
        // old shim preserved under the *old* owner suffix (upstream $shim.$shim_app)
        assert!(shims.join("git.shim.git").exists(), "backup missing");
        assert!(shims.join("git.exe").exists(), "stub missing");
        // new shim now points at the overwriting package
        let meta = std::fs::read_to_string(shims.join("git.shim")).unwrap();
        assert!(
            meta.contains(r"apps\bgit\current\bgit.exe"),
            "unexpected meta: {meta}"
        );
        assert_eq!(conflict_count(&mut rx), 1);
    }

    #[test]
    fn test_add_unknown_owner_warns_and_overwrites() {
        let root = test_utils::tmpdir("shim_add_unknown");
        let session = test_utils::test_session(&root);
        let mut rx = session.event_bus().receiver().unwrap();
        let shims = root.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("foo.shim"), "not a scoop shim at all").unwrap();

        add_with_targets(
            &root,
            &session,
            &make_package("foo", r#"[["main.exe", "foo"]]"#),
        )
        .unwrap();

        let meta = std::fs::read_to_string(shims.join("foo.shim")).unwrap();
        assert!(
            meta.contains(r"apps\foo\current\main.exe"),
            "unexpected meta: {meta}"
        );
        // unknown owner -> warned, but no rename (upstream also fails to rename)
        assert!(!shims.join("foo.shim.foo").exists());
        assert_eq!(conflict_count(&mut rx), 1);
    }

    #[test]
    fn test_add_script_shim_conflict_renames_all_files() {
        let root = test_utils::tmpdir("shim_add_ps_conflict");
        let session = test_utils::test_session(&root);
        let mut rx = session.event_bus().receiver().unwrap();
        add_with_targets(
            &root,
            &session,
            &make_package("alpha", r#"[["tool.ps1", "tool"]]"#),
        )
        .unwrap();
        add_with_targets(
            &root,
            &session,
            &make_package("beta", r#"[["tool2.ps1", "tool"]]"#),
        )
        .unwrap();

        let shims = root.join("shims");
        // upstream warns per file (`$shim.ps1`, `$shim.cmd`, `$shim`), so
        // every generated shim is backed up under the *old* owner...
        assert!(shims.join("tool.ps1.alpha").exists(), "ps1 backup missing");
        assert!(shims.join("tool.cmd.alpha").exists(), "cmd backup missing");
        assert!(shims.join("tool.alpha").exists(), "sh backup missing");
        // ...and the new files point at the overwriting package
        assert!(shims.join("tool.cmd").exists());
        assert_eq!(conflict_count(&mut rx), 3);
    }

    #[test]
    fn test_add_shim_no_junction_points_at_version_dir() {
        let root = test_utils::tmpdir("shim_add_no_junction");
        let config_path = root.join("hok.json");
        let root_escaped = root.to_string_lossy().replace('\\', "\\\\");
        let cache_escaped = root.join("cache").to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            &config_path,
            format!(
                r#"{{"root_path": "{}", "cache_path": "{}", "no_junction": true}}"#,
                root_escaped, cache_escaped
            ),
        )
        .unwrap();
        let session = crate::Session::new_with(&config_path).unwrap();
        let pkg = make_package("foo", r#"[["main.exe", "foo"]]"#);

        add_with_targets(&root, &session, &pkg).unwrap();

        let shims = root.join("shims");
        let meta = std::fs::read_to_string(shims.join("foo.shim")).unwrap();
        assert!(
            meta.contains(r"apps\foo\1.0.0\main.exe"),
            "no_junction shim should point at the version dir: {meta}"
        );
        // still an absolute path (upstream `$resolved_path`), just under the
        // version dir instead of the `current` junction
        let root_abs = root.to_string_lossy().to_string();
        assert!(
            meta.starts_with(&format!("path = \"{root_abs}\\")),
            "no_junction shim must embed an absolute path: {meta}"
        );
    }

    #[test]
    fn test_remove_other_package_restores_backup() {
        let root = test_utils::tmpdir("shim_remove_restore");
        let session = test_utils::test_session(&root);
        let pkg_x = make_package("git", r#"[["git.exe", "git"]]"#);
        let pkg_y = make_package("bgit", r#"[["bgit.exe", "git"]]"#);
        add_with_targets(&root, &session, &pkg_x).unwrap();
        add_with_targets(&root, &session, &pkg_y).unwrap();

        // removing the overwriter (bgit) must restore git's shim
        mark_installed(&pkg_y);
        remove(&session, &pkg_y).unwrap();

        let shims = root.join("shims");
        assert!(shims.join("git.shim").exists(), "main shim missing");
        let meta = std::fs::read_to_string(shims.join("git.shim")).unwrap();
        assert!(
            meta.contains(r"apps\git\current\git.exe"),
            "expected git's shim restored: {meta}"
        );
        assert!(shims.join("git.exe").exists(), "stub must remain");
    }

    #[test]
    fn test_remove_overwritten_package_keeps_owner_shim() {
        let root = test_utils::tmpdir("shim_remove_overwritten");
        let session = test_utils::test_session(&root);
        let pkg_x = make_package("git", r#"[["git.exe", "git"]]"#);
        let pkg_y = make_package("bgit", r#"[["bgit.exe", "git"]]"#);
        add_with_targets(&root, &session, &pkg_x).unwrap();
        add_with_targets(&root, &session, &pkg_y).unwrap();

        // removing the overwritten package (git) must only drop its backup
        mark_installed(&pkg_x);
        remove(&session, &pkg_x).unwrap();

        let shims = root.join("shims");
        assert!(
            !shims.join("git.shim.git").exists(),
            "backup should be gone"
        );
        let meta = std::fs::read_to_string(shims.join("git.shim")).unwrap();
        assert!(
            meta.contains(r"apps\bgit\current\bgit.exe"),
            "bgit's shim must stay: {meta}"
        );
        assert!(shims.join("git.exe").exists(), "stub stays");
    }

    #[test]
    fn test_add_remove_dotted_shim_names() {
        // `bin` entries support two forms: a plain string or an array. A
        // dotted name must survive parsing (`leaf_base` strips only the
        // final `.exe`; the explicit array form keeps `def[1]` verbatim)
        // and stay consistent between add and remove — the `.shim` metadata
        // must be found and removed as `foo.bar.shim`, never `foo.shim`.
        for (bin_json, expect) in [
            (r#"[["main.exe", "foo.bar"]]"#, "foo.bar"), // array form
            (r#"["foo.bar.exe"]"#, "foo.bar"),           // string form
        ] {
            let root = test_utils::tmpdir("shim_remove_dotted");
            let session = test_utils::test_session(&root);
            let pkg = make_package("foo", bin_json);

            add_with_targets(&root, &session, &pkg).unwrap();
            let shims = root.join("shims");
            assert!(
                shims.join(format!("{expect}.exe")).exists(),
                "add must create {expect}.exe stub for {bin_json}"
            );
            assert!(
                shims.join(format!("{expect}.shim")).exists(),
                "add must create {expect}.shim for {bin_json}"
            );

            mark_installed(&pkg);
            remove(&session, &pkg).unwrap();
            assert!(
                !shims.join(format!("{expect}.shim")).exists(),
                "remove must delete {expect}.shim for {bin_json}"
            );
            assert!(
                !shims.join(format!("{expect}.exe")).exists(),
                "remove must delete the orphaned {expect}.exe stub for {bin_json}"
            );
        }
    }

    /// Target resolution mirrors upstream `create_shims`: the app dir wins,
    /// the entry as given is tried next, and a name that resolves nowhere
    /// aborts instead of producing a shim that silently does nothing.
    #[test]
    fn resolve_shim_target_matches_upstream_create_shims() {
        let root = test_utils::tmpdir("shim_resolve_target");
        let apps = root.join("apps");
        let current = apps.join("pkg").join("current");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("tool.exe"), "x").unwrap();

        // 1. `$dir\$target`
        let shim = Shim::new(vec!["tool.exe"]);
        assert_eq!(
            Path::new(&resolve_shim_target(&shim, &apps, "pkg", "current").unwrap()),
            current.join("tool.exe")
        );

        // 1b. `..` segments in the entry are folded away (upstream's
        // `Convert-Path`), so the stored target stays canonical.
        std::fs::create_dir_all(current.join("bin")).unwrap();
        let shim = Shim::new(vec!["bin\\..\\tool.exe"]);
        assert_eq!(
            Path::new(&resolve_shim_target(&shim, &apps, "pkg", "current").unwrap()),
            current.join("tool.exe")
        );

        // 3. nothing found → the missing-target error (upstream's `abort`).
        let shim = Shim::new(vec!["hok-no-such-shim-target-9b2.exe"]);
        assert!(matches!(
            resolve_shim_target(&shim, &apps, "pkg", "current"),
            Err(crate::Error::ShimTargetMissing(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── add_custom / remove_by_name (hok shim add / rm) ───────────────────────

    #[test]
    fn add_custom_creates_shim_files() {
        let root = test_utils::tmpdir("shim_add_custom");
        let session = test_utils::test_session(&root);
        let target = root.join("tool.exe");
        std::fs::write(&target, b"MZ").unwrap();

        add_custom(&session, "mytool", target.to_str().unwrap(), &[]).unwrap();

        let shims = session.shims_dir();
        // Executable targets get the native embedded shim (same as the
        // package path): .exe stub + .shim metadata.
        assert!(shims.join("mytool.exe").exists(), ".exe stub");
        assert!(shims.join("mytool.shim").exists(), ".shim metadata");
        let meta = std::fs::read_to_string(shims.join("mytool.shim")).unwrap();
        assert!(meta.contains("tool.exe"), "target in .shim: {meta}");
    }

    #[test]
    fn add_custom_with_args_then_remove() {
        let root = test_utils::tmpdir("shim_add_args");
        let session = test_utils::test_session(&root);
        let target = root.join("tool.exe");
        std::fs::write(&target, b"MZ").unwrap();

        add_custom(
            &session,
            "mytool",
            target.to_str().unwrap(),
            &["--flag".to_string(), "value".to_string()],
        )
        .unwrap();
        let shims = session.shims_dir();
        let meta = std::fs::read_to_string(shims.join("mytool.shim")).unwrap();
        assert!(
            meta.contains("args = --flag\r\nargs = value\r\n"),
            "args in meta: {meta}"
        );

        assert!(remove_by_name(&session, "mytool").unwrap());
        assert!(!shims.join("mytool.cmd").exists());
        assert!(!shims.join("mytool.shim").exists());
        // Second removal finds nothing.
        assert!(!remove_by_name(&session, "mytool").unwrap());
    }

    #[test]
    fn remove_by_name_restores_backup() {
        let root = test_utils::tmpdir("shim_rm_backup");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        // A shim whose .cmd was taken over by another package (backup).
        std::fs::write(shims.join("shared.cmd"), "main").unwrap();
        std::fs::write(shims.join("shared.cmd.otherpkg"), "backup").unwrap();

        assert!(remove_by_name(&session, "shared").unwrap());
        // The backup is restored as the main .cmd.
        let restored = std::fs::read_to_string(shims.join("shared.cmd")).unwrap();
        assert_eq!(restored, "backup", "backup must be restored");
        assert!(!shims.join("shared.cmd.otherpkg").exists());
    }

    // ─── `.shim` metadata parsing & `info` details ──────────────────────────

    /// Field semantics mirror Scoop's `Read-ShimFile`: repeated `args`
    /// accumulate, keys are case-insensitive, the `env:` prefixes keep their
    /// meaning and a bare key is a default like `env:`.
    #[test]
    fn parse_shim_file_matches_scoop_field_semantics() {
        let shim = parse_shim_text(
            "path = \"C:\\apps\\foo\\foo.exe\"\r\n\
             args = --flag\r\n\
             args = \"two words\"\r\n\
             CWD = sub\r\n\
             elevate = YES\r\n\
             env:FOO = default\r\n\
             env?:BAR = when-absent\r\n\
             env!:BAZ = forced\r\n\
             BARE = bare\r\n",
        );
        assert_eq!(shim.path.as_deref(), Some("\"C:\\apps\\foo\\foo.exe\""));
        assert_eq!(shim.args, ["--flag", "\"two words\""]);
        assert_eq!(shim.cwd.as_deref(), Some("sub"));
        assert!(shim.elevate);
        assert_eq!(
            shim.env,
            [
                ("env:".to_owned(), "FOO".to_owned(), "default".to_owned()),
                (
                    "env?:".to_owned(),
                    "BAR".to_owned(),
                    "when-absent".to_owned()
                ),
                ("env!:".to_owned(), "BAZ".to_owned(), "forced".to_owned()),
                (String::new(), "BARE".to_owned(), "bare".to_owned()),
            ]
        );
        assert!(shim.diagnostics.is_empty());
    }

    /// Malformed lines and suspicious values are diagnostics, not failures —
    /// the same four cases Scoop's reader reports.
    #[test]
    fn parse_shim_file_reports_diagnostics_like_scoop() {
        let shim = parse_shim_text(
            "path = a\n\
             no equals sign\n\
             path = b\n\
             env: = x\n\
             path = /rooted\n",
        );
        assert_eq!(shim.path.as_deref(), Some("/rooted"));
        assert_eq!(
            shim.diagnostics,
            [
                "line 2: line has no key",
                // The diagnostic is reported when the *replacement* appears and
                // names the shadowed line, so the two paths produce two.
                "line 1: a later path replaces this one",
                "line 4: env: names no variable",
                "line 3: a later path replaces this one",
                "line 5: path must not start with a slash",
            ]
        );
    }

    /// Comments and blank lines are skipped; a key may be adjacent to `=`.
    #[test]
    fn parse_shim_file_skips_comments_and_allows_key_value() {
        let shim = parse_shim_text("# c\n; c\n// c\n\npath=x\nargs=a\n");
        assert_eq!(shim.path.as_deref(), Some("x"));
        assert_eq!(shim.args, ["a"]);
        assert!(shim.diagnostics.is_empty());
    }

    /// `%~dp0` is replaced case-insensitively, directory plus trailing `\`.
    #[test]
    fn dp0_expands_to_the_directory_with_a_trailing_separator() {
        let dir = std::path::Path::new(r"C:\apps\foo\current");
        // Scoop appends a separator unconditionally, so a value that already
        // starts with one keeps both — `C:\apps\foo\current\\bin` is what the
        // shim would produce too.
        assert_eq!(
            replace_dp0(r"%~dp0\bin\tool.exe", Some(dir)),
            r"C:\apps\foo\current\\bin\tool.exe"
        );
        assert_eq!(
            replace_dp0(r"%~DP0x %~dp0y", Some(dir)),
            r"C:\apps\foo\current\x C:\apps\foo\current\y"
        );
        // No directory available leaves the marker alone.
        assert_eq!(replace_dp0(r"%~dp0", None), r"%~dp0");
    }

    /// `%ENV%` expansion keeps unknown names and `%%` verbatim, like
    /// `ExpandEnvironmentStringsW`.
    #[test]
    fn expand_env_keeps_unknown_names() {
        assert_eq!(expand_env("%NOPE%"), "%NOPE%");
        assert_eq!(expand_env("%%"), "%%");
        assert_eq!(expand_env("plain"), "plain");
    }

    /// The body's declared version and capability list come from the resource
    /// `build.rs` embeds — this is the end-to-end check that a shim hok writes
    /// declares itself the way `shim info -v` reads it.
    #[test]
    fn embedded_shim_declares_its_version_and_features() {
        let info = internal::pe::version_info_from_bytes(HOK_SHIM_BYTES)
            .expect("the embedded shim carries a VERSIONINFO resource");
        assert_eq!(info.version(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(
            info.features(),
            ["cwd", "env", "env-force", "expand", "dp0", "elevate"]
        );
        // A GUI shim is the same image with the subsystem flipped, so it
        // declares the same body contract.
        let gui = internal::pe::version_info_from_bytes(&gui_body())
            .expect("the flipped GUI shim carries a VERSIONINFO resource");
        assert_eq!(gui.version(), info.version());
        assert_eq!(gui.features(), info.features());
        // The origin check needs one comparison: `body_hash` zeroes the
        // subsystem field, so the flipped copy hashes like the console body.
        let root = test_utils::tmpdir("shim_body_variants");
        let session = test_utils::test_session(&root);
        for (name, bytes) in [
            ("console.exe", HOK_SHIM_BYTES.to_vec()),
            ("gui.exe", gui_body()),
        ] {
            let path = root.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(body_origin(&session, &path), "bundled", "{name}");
        }
    }

    /// The embedded templates are reported as `bundled`; anything else is
    /// `custom`, and a body without a declaration renders `unknown`.
    #[test]
    fn body_origin_distinguishes_bundled_from_custom() {
        let root = test_utils::tmpdir("shim_body_origin");
        let session = test_utils::test_session(&root);
        let bundled = root.join("bundled.exe");
        std::fs::write(&bundled, HOK_SHIM_BYTES).unwrap();
        assert_eq!(body_origin(&session, &bundled), "bundled");
        assert_eq!(
            body_info(&session, &bundled).version,
            env!("CARGO_PKG_VERSION")
        );

        let custom = root.join("custom.exe");
        std::fs::write(&custom, b"not a PE image at all").unwrap();
        assert_eq!(body_origin(&session, &custom), "custom");
        let info = body_info(&session, &custom);
        assert_eq!(info.version, "unknown");
        assert!(info.features.is_empty());
    }

    /// `shim_details` renders upstream's field set: the target is unquoted,
    /// `Env` keeps the `env:` prefixes, and diagnostics join with `; `.
    #[test]
    fn shim_details_carries_upstream_fields() {
        let root = test_utils::tmpdir("shim_details_fields");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("probe.exe"), HOK_SHIM_BYTES).unwrap();
        std::fs::write(
            shims.join("probe.shim"),
            "path = \"C:\\apps\\foo\\foo.exe\"\r\n\
             args = --flag\r\n\
             cwd = sub\r\n\
             elevate = false\r\n\
             env:FOO = bar\r\n\
             oops\r\n",
        )
        .unwrap();

        let plain = shim_details(&session, &shims.join("probe.shim"), false);
        assert_eq!(plain.info.name, "probe");
        assert_eq!(plain.shim_type, "Application");
        assert_eq!(plain.target.as_deref(), Some(r"C:\apps\foo\foo.exe"));
        assert_eq!(plain.args.as_deref(), Some("--flag"));
        assert_eq!(plain.cwd.as_deref(), Some("sub"));
        assert_eq!(plain.elevate, Some(false));
        assert_eq!(plain.env.as_deref(), Some("env:FOO = bar"));
        assert_eq!(
            plain.diagnostics.as_deref(),
            Some("line 6: line has no key")
        );
        assert!(plain.body.is_none(), "-v is what adds the body block");

        let detailed = shim_details(&session, &shims.join("probe.shim"), true);
        let body = detailed.body.expect("verbose details carry the body");
        assert_eq!(body.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(body.origin, "bundled");

        // A body that declares `dp0`/`expand` gets the values resolved the way
        // the shim would compute them: `%~dp0` is the target's directory, and
        // unknown `%ENV%` names stay verbatim.
        std::fs::write(shims.join("resolved.exe"), HOK_SHIM_BYTES).unwrap();
        std::fs::write(
            shims.join("resolved.shim"),
            "path = \"C:\\apps\\foo\\foo.exe\"\r\n\
             args = --dir \"%~dp0\"\r\n\
             cwd = %~dp0sub\r\n\
             env:UNKNOWN = %HOK_TEST_NOT_SET%\r\n",
        )
        .unwrap();
        let resolved = shim_details(&session, &shims.join("resolved.shim"), true);
        assert_eq!(resolved.args.as_deref(), Some("--dir \"C:\\apps\\foo\\\""));
        assert_eq!(resolved.cwd.as_deref(), Some("C:\\apps\\foo\\sub"));
        assert_eq!(
            resolved.env.as_deref(),
            Some("env:UNKNOWN = %HOK_TEST_NOT_SET%")
        );
    }

    // ─── `shim update` / `shim alter` ───────────────────────────────────────

    /// `update_shims` replaces every stub with the embedded body, following the
    /// target's subsystem; a script-only shim has no stub to replace.
    #[test]
    fn update_refreshes_stubs_and_keeps_the_gui_variant() {
        let root = test_utils::tmpdir("shim_update");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();

        let console = root.join("console.exe");
        test_utils::write_fake_pe(&console, 3);
        let gui = root.join("gui.exe");
        test_utils::write_fake_pe(&gui, 2);
        for (name, target) in [("console", &console), ("gui", &gui)] {
            std::fs::write(
                shims.join(format!("{name}.shim")),
                format!("path = \"{}\"\r\n", target.display()),
            )
            .unwrap();
            std::fs::write(shims.join(format!("{name}.exe")), b"stale").unwrap();
        }
        // No `.exe`: a `.ps1`-only shim is not refreshed.
        std::fs::write(shims.join("script.ps1"), "# script").unwrap();

        let report = update_shims(&session, &[]).unwrap();
        assert_eq!(report.updated, 2, "{report:?}");
        assert!(report.skipped.is_empty());
        assert_eq!(
            std::fs::read(shims.join("console.exe")).unwrap(),
            HOK_SHIM_BYTES
        );
        assert_eq!(std::fs::read(shims.join("gui.exe")).unwrap(), gui_body());
        assert!(!shims.join("script.exe").exists());
    }

    /// A name filter refreshes only the named shims.
    #[test]
    fn update_honors_the_name_filter() {
        let root = test_utils::tmpdir("shim_update_filter");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        let target = root.join("app.exe");
        test_utils::write_fake_pe(&target, 3);
        for name in ["first", "second"] {
            std::fs::write(
                shims.join(format!("{name}.shim")),
                format!("path = \"{}\"\r\n", target.display()),
            )
            .unwrap();
            std::fs::write(shims.join(format!("{name}.exe")), b"stale").unwrap();
        }

        let report = update_shims(&session, &["first".to_owned()]).unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(
            std::fs::read(shims.join("first.exe")).unwrap(),
            HOK_SHIM_BYTES
        );
        assert_eq!(std::fs::read(shims.join("second.exe")).unwrap(), b"stale");
    }

    /// The old-Scoop `\Sysnative\` path is migrated to the real System32 path.
    #[test]
    fn update_migrates_sysnative_paths() {
        let root = test_utils::tmpdir("shim_update_sysnative");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("probe.exe"), HOK_SHIM_BYTES).unwrap();
        std::fs::write(
            shims.join("probe.shim"),
            "path = \"C:\\Windows\\Sysnative\\probe.exe\"\r\n",
        )
        .unwrap();

        update_shims(&session, &[]).unwrap();
        let migrated = std::fs::read_to_string(shims.join("probe.shim")).unwrap();
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
        assert!(
            migrated.contains(&format!("{system_root}\\System32\\probe.exe")),
            "{migrated}"
        );
        assert!(!migrated.contains("Sysnative"), "{migrated}");
    }

    /// `alter_shim` swaps the active file with the `.{app}` backup and keeps the
    /// previous provider as `.{old source}`.
    #[test]
    fn alter_swaps_the_active_variant() {
        let root = test_utils::tmpdir("shim_alter");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(shims.join("demo.exe"), HOK_SHIM_BYTES).unwrap();
        std::fs::write(
            shims.join("demo.shim"),
            "path = \"C:\\apps\\appa\\current\\demo.exe\"\r\n",
        )
        .unwrap();
        std::fs::write(
            shims.join("demo.shim.otherapp"),
            "path = \"C:\\apps\\otherapp\\current\\demo.exe\"\r\n",
        )
        .unwrap();

        let outcome = alter_shim(&session, &shims.join("demo.shim"), "otherapp").unwrap();
        assert_eq!(
            outcome,
            AlterOutcome::Switched {
                source: "appa".to_owned(),
                new_app: "otherapp".to_owned(),
            }
        );
        assert!(
            std::fs::read_to_string(shims.join("demo.shim"))
                .unwrap()
                .contains("otherapp"),
            "the backup must become active"
        );
        assert!(
            std::fs::read_to_string(shims.join("demo.shim.appa"))
                .unwrap()
                .contains("appa"),
            "the previous source must be kept as an alternative"
        );
        assert!(!shims.join("demo.shim.otherapp").exists());

        // Selecting the current source changes nothing.
        let unchanged = alter_shim(&session, &shims.join("demo.shim"), "otherapp").unwrap();
        assert_eq!(
            unchanged,
            AlterOutcome::Unchanged {
                source: "otherapp".to_owned()
            }
        );
    }

    // ─── shim template package ─────────────────────────────────────────────

    /// Write `bytes` as the configured template package's `shim.exe` and
    /// register the package name.
    fn install_template(session: &Session, root: &Path, source: &str, bytes: &[u8]) {
        let template = root
            .join("apps")
            .join(source)
            .join("current")
            .join("shim.exe");
        std::fs::create_dir_all(template.parent().unwrap()).unwrap();
        std::fs::write(&template, bytes).unwrap();
        crate::config::set(session, "shim", source).unwrap();
    }

    /// A body that differs from the embedded one but is still a valid shim
    /// image (same machine, same resource).
    fn distinct_template_body() -> Vec<u8> {
        let mut bytes = HOK_SHIM_BYTES.to_vec();
        bytes.extend_from_slice(b"template-marker");
        bytes
    }

    /// `template_body` copies the configured package's body and patches the
    /// subsystem to match the target, instead of switching embedded variants.
    #[test]
    fn template_body_uses_the_configured_package() {
        let root = test_utils::tmpdir("shim_template_body");
        let session = test_utils::test_session(&root);
        let bytes = distinct_template_body();
        install_template(&session, &root, "tpl", &bytes);

        let console = template_body(&session, false);
        assert_eq!(
            console, bytes,
            "the package body is used for a console target"
        );
        let gui = template_body(&session, true);
        assert_eq!(gui.len(), bytes.len());

        let gui_path = root.join("patched-gui.exe");
        std::fs::write(&gui_path, &gui).unwrap();
        assert!(internal::pe::is_gui(&gui_path), "subsystem must be flipped");

        // The package body is reported under the package's name, not `custom`.
        let installed = session.shims_dir().join("demo.exe");
        std::fs::create_dir_all(session.shims_dir()).unwrap();
        std::fs::write(&installed, &bytes).unwrap();
        assert_eq!(body_origin(&session, &installed), "tpl");
    }

    /// A template for another architecture is refused and the embedded body is
    /// used instead.
    #[test]
    fn template_body_falls_back_for_a_foreign_architecture() {
        let root = test_utils::tmpdir("shim_template_arch");
        let session = test_utils::test_session(&root);
        let mut bytes = distinct_template_body();
        // `IMAGE_FILE_MACHINE_ARM64` at PE + 4.
        let pe_off =
            u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
        bytes[pe_off + 4..pe_off + 6].copy_from_slice(&0xAA64u16.to_le_bytes());
        install_template(&session, &root, "tpl", &bytes);

        assert_eq!(template_body(&session, false), HOK_SHIM_BYTES);
        assert_eq!(template_body(&session, true), gui_body());
    }

    /// `update_shims` refreshes stubs from the configured template, and a
    /// configured-but-missing package falls back to the embedded body.
    #[test]
    fn update_uses_the_configured_template() {
        let root = test_utils::tmpdir("shim_update_template");
        let session = test_utils::test_session(&root);
        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        let target = root.join("app.exe");
        test_utils::write_fake_pe(&target, 3);
        std::fs::write(
            shims.join("demo.shim"),
            format!("path = \"{}\"\r\n", target.display()),
        )
        .unwrap();
        std::fs::write(shims.join("demo.exe"), b"stale").unwrap();

        let bytes = distinct_template_body();
        install_template(&session, &root, "tpl", &bytes);
        update_shims(&session, &[]).unwrap();
        assert_eq!(std::fs::read(shims.join("demo.exe")).unwrap(), bytes);

        // The package vanished: the embedded body takes over again.
        std::fs::remove_dir_all(root.join("apps").join("tpl")).unwrap();
        update_shims(&session, &[]).unwrap();
        assert_eq!(
            std::fs::read(shims.join("demo.exe")).unwrap(),
            HOK_SHIM_BYTES
        );
    }

    /// `refresh_all_shims` restores the session's scope flag afterwards.
    #[test]
    fn refresh_all_shims_restores_the_scope() {
        let root = test_utils::tmpdir("shim_refresh_scope");
        let session = test_utils::test_session(&root);
        session.set_global(true);
        let _ = refresh_all_shims(&session);
        assert!(
            session.is_global(),
            "the caller's scope must survive the hook"
        );
    }
}
