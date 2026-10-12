//! Path manipulation utilities.
//!
//! Provides Scoop-compatible path normalisation and segment-level
//! operations used across the codebase.
//!
//! # Design
//!
//! - **Normalisation**: [`normalize_path()`] resolves `.` and `..`
//!   segments, converts backslashes to forward slashes, and produces
//!   a canonical representation for comparison and display.
//! - **Segment helpers**: [`leaf()`] returns the final path component;
//!   [`leaf_base()`] strips the extension; `without_leaf()` returns
//!   the parent path.

use std::path::{Component, Path, PathBuf};

/// A directory that looks like a package version dir: `current`, or
/// containing a digit (e.g. `2.44.0`, `nightly-20240801`).
pub(crate) fn is_version_dir(s: &str) -> bool {
    s == "current" || s.chars().any(|c| c.is_ascii_digit())
}

// ─── User environment directories ────────────────────────────────────────
// `dirs`-compatible helpers backed by environment variables only. Three call
// sites used `dirs`, which dragged in `dirs-sys` + `windows-sys 0.48`; the
// lookups below are Windows-first with a generic fallback, so no `cfg` branch
// is needed. A missing variable yields `None` so callers fall back instead of
// panicking (service accounts, stripped environments).

/// User home directory: `%USERPROFILE%`, falling back to `$HOME`.
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Per-user configuration directory: `%APPDATA%` (Roaming) on Windows,
/// `$XDG_CONFIG_HOME` or `$HOME/.config` elsewhere.
pub(crate) fn config_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".config")))
}

/// Return the Leaf, i.e. file name (with extension), or directory name
/// of given path.
#[inline(always)]
pub fn leaf<P: AsRef<Path> + ?Sized>(path: &P) -> Option<&str> {
    path.as_ref().file_name().and_then(|s| s.to_str())
}

/// Return the LeafBase, i.e. file name without extension, for given file path.
///
/// If the given path is a directory, it returns the `Leaf` of the path instead.
#[inline(always)]
pub fn leaf_base<P: AsRef<Path> + ?Sized>(path: &P) -> Option<&str> {
    path.as_ref().file_stem().and_then(|s| s.to_str())
}

// ─── Scoop layout helpers ────────────────────────────────────────────────
// Root-parameterised layout resolver, kept for call sites that carry only a
// resolved root instead of a `Session`: the rayon scans in `package::query`
// hand their workers plain values (`root_path`, `apps_dir`, `no_junction`) and
// borrow no session state. This is a data-threading choice, not a thread-safety
// requirement — `Session` is `Sync + Send` since the RwLock/AtomicBool/OnceLock
// refactor (locked in by `session.rs` `session_is_sync_send`). All other layout
// accessors live on `Session` (`session.apps_dir()` etc.).
//
// # User-level vs effective root
//
// `buckets` are pinned to the *user-level* root even for global installs
// (upstream `$scoopdir\buckets`, buckets.ps1:1) — callers MUST pass
// `config.root_path()` here, never the effective root.

/// `<root>/buckets/<name>`. NOTE: user-level root, see module docs.
#[inline]
pub fn bucket_dir(root: &Path, name: &str) -> PathBuf {
    root.join("buckets").join(name)
}

/// Normalize a path, removing things like `.` and `..`.
///
/// CAUTION: This does not resolve symlinks (unlike
/// [`std::fs::canonicalize`]). This may cause incorrect or surprising
/// behavior at times. This should be used carefully. Unfortunately,
/// [`std::fs::canonicalize`] can be hard to use correctly, since it can often
/// fail, or on Windows returns annoying device paths.
///
/// This function is copied from Cargo.
pub fn normalize_path<P: AsRef<Path>>(path: P) -> PathBuf {
    let mut components = path.as_ref().components().peekable();
    let mut ret = if let Some(c @ Component::Prefix(..)) = components.peek().cloned() {
        components.next();
        PathBuf::from(c.as_os_str())
    } else {
        PathBuf::new()
    };

    for component in components {
        match component {
            Component::Prefix(..) => unreachable!(),
            Component::RootDir => {
                ret.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                ret.pop();
            }
            Component::Normal(c) => {
                ret.push(c);
            }
        }
    }
    ret
}

/// Compute `target` relative to `base` with Windows path semantics, or
/// `None` when the two paths are on different drives (no relative form
/// exists — the caller falls back to the absolute path).
///
/// Mirrors upstream Scoop's `Resolve-Path -Relative` (lib/core.ps1
/// `shim()`), which resolves the target from the shims directory: on the
/// same drive it yields `..\apps\...`; across drives it returns a
/// drive-qualified path, which upstream detects (`^(\.\\)?\w:.*$`) and
/// treats as absolute. Component comparison is case-insensitive, matching
/// Windows path semantics.
pub fn relative_to(base: &Path, target: &Path) -> Option<PathBuf> {
    use Component::*;

    let base_comp: Vec<Component> = base.components().collect();
    let target_comp: Vec<Component> = target.components().collect();

    // Windows drive prefixes must match (case-insensitively); anything
    // else (non-prefixed base, different drives) has no relative form.
    let same_drive = match (base_comp.first(), target_comp.first()) {
        (Some(Prefix(a)), Some(Prefix(b))) => {
            let a = a.as_os_str().to_string_lossy().to_ascii_lowercase();
            let b = b.as_os_str().to_string_lossy().to_ascii_lowercase();
            a == b
        }
        _ => false,
    };
    if !same_drive {
        return None;
    }

    let mut common = 0usize;
    while common < base_comp.len()
        && common < target_comp.len()
        && same_component(base_comp[common], target_comp[common])
    {
        common += 1;
    }

    let mut rel = PathBuf::new();
    for _ in common..base_comp.len() {
        rel.push("..");
    }
    for comp in &target_comp[common..] {
        rel.push(comp.as_os_str());
    }
    Some(rel)
}

/// Case-insensitive component equality for path comparison (Windows
/// semantics); non-`Normal` components compare structurally.
fn same_component(a: Component, b: Component) -> bool {
    match (a, b) {
        (Component::Normal(x), Component::Normal(y)) => {
            let x = x.to_string_lossy().to_ascii_lowercase();
            let y = y.to_string_lossy().to_ascii_lowercase();
            x == y
        }
        (Component::Prefix(x), Component::Prefix(y)) => {
            let x = x.as_os_str().to_string_lossy().to_ascii_lowercase();
            let y = y.as_os_str().to_string_lossy().to_ascii_lowercase();
            x == y
        }
        _ => a == b,
    }
}

/// Whether `check` is `dir` itself or lives under it, mirroring upstream
/// Scoop's `is_in_dir` (`lib/core.ps1:695-704`).
///
/// Both sides are first made absolute — a relative path resolves against the
/// current directory, upstream's `Get-AbsolutePath` — and lexically
/// normalized, so a `..` escape is folded out before the comparison. The
/// comparison is case-insensitive (Windows path semantics), and a different
/// drive has no relative form, so it counts as outside.
///
/// Used by the install-engine guards that must reject a manifest path
/// escaping the app directory (`installer.file`, `env_add_path`).
pub(crate) fn is_in_dir(dir: &Path, check: &Path) -> bool {
    let absolute = |p: &Path| match std::path::absolute(p) {
        Ok(abs) => normalize_path(abs),
        Err(_) => normalize_path(p),
    };
    let dir = absolute(dir);
    let check = absolute(check);
    match relative_to(&dir, &check) {
        Some(rel) => {
            !rel.is_absolute()
                && !rel
                    .components()
                    .any(|component| component == Component::ParentDir)
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_to_same_drive() {
        let base = Path::new(r"C:\scoop\shims");
        let target = Path::new(r"C:\scoop\apps\git\current\git.ps1");
        assert_eq!(
            relative_to(base, target).unwrap().to_string_lossy(),
            r"..\apps\git\current\git.ps1"
        );
    }

    #[test]
    fn relative_to_case_insensitive() {
        let base = Path::new(r"c:\scoop\shims");
        let target = Path::new(r"C:\Scoop\apps\git\current\git.ps1");
        assert_eq!(
            relative_to(base, target).unwrap().to_string_lossy(),
            r"..\apps\git\current\git.ps1"
        );
    }

    #[test]
    fn relative_to_cross_drive_is_none() {
        let base = Path::new(r"C:\scoop\shims");
        let target = Path::new(r"D:\scoop\apps\git\current\git.ps1");
        assert!(relative_to(base, target).is_none());
    }

    #[test]
    fn relative_to_relative_base_is_none() {
        let base = Path::new(r"shims");
        let target = Path::new(r"C:\scoop\apps\git\current\git.ps1");
        assert!(relative_to(base, target).is_none());
    }

    /// Upstream `is_in_dir`'s boundary: the directory itself counts, a child
    /// must be separated by a separator, the comparison ignores case, a `..`
    /// escape normalizes out, and another drive is outside.
    #[test]
    fn is_in_dir_matches_upstream_boundaries() {
        let dir = Path::new(r"C:\scoop\apps\foo\current");
        assert!(is_in_dir(dir, dir), "the directory itself is inside");
        assert!(is_in_dir(dir, &dir.join("sub").join("a.exe")));
        assert!(
            is_in_dir(Path::new(r"C:\scoop\apps\FOO\current"), &dir.join("a.exe")),
            "the comparison must be case-insensitive"
        );
        assert!(
            is_in_dir(dir, &dir.join("bin").join("..").join("a.exe")),
            "a `..` that stays inside is still inside"
        );
        assert!(
            !is_in_dir(dir, &dir.join("..").join("..").join("other.exe")),
            "a `..` escape must normalize out of the directory"
        );
        // Same prefix, different component.
        assert!(!is_in_dir(dir, Path::new(r"C:\scoop\apps\foo\current2")));
        assert!(!is_in_dir(dir, Path::new(r"C:\scoop\apps\foo")));
        assert!(!is_in_dir(dir, Path::new(r"D:\elsewhere\a.exe")));

        // A relative pair resolves against the CWD on both sides (upstream
        // `Get-AbsolutePath`), so containment still holds.
        assert!(is_in_dir(
            Path::new("apps"),
            Path::new(r"apps\pkg\a.exe")
        ));
        assert!(!is_in_dir(Path::new("apps"), Path::new(r"other\a.exe")));
    }
}
