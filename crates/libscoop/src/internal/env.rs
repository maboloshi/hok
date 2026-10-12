//! Environment variable management via the Windows Registry.
//!
//! Reads and writes persistent environment variables stored in the
//! registry — user scope (`HKCU\Environment`) or machine scope
//! (`HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`,
//! used by `--global` installs and requiring administrator privileges).
//! Used by package operations to manage `PATH` entries and other
//! environment changes.
//!
//! # Design
//!
//! - **Registry-backed**: Uses `winreg` to access Windows' persistent
//!   environment storage — the only reliable way to make environment
//!   changes that survive a process restart.
//! - **Two scopes**: [`EnvScope`] selects the hive; the global scope maps
//!   to Scoop's `-Global` env operations.
//! - **Value-type preservation**: [`set()`] keeps the existing registry
//!   value type (or picks `REG_EXPAND_SZ` for values containing `%`),
//!   mirroring Scoop's `Set-EnvVar` — so a `REG_EXPAND_SZ` `PATH` with
//!   `%SystemRoot%` is not downgraded to a literal `REG_SZ`.
//! - **Sub-module split**: The `windows` sub-module contains the raw
//!   Registry access; the parent module wraps it in higher-level helpers
//!   like [`get_path_like_env()`].
//! - **Broadcast on write**: every successful [`set()`] also broadcasts a
//!   `WM_SETTINGCHANGE`/`Environment` notification (upstream `Publish-EnvVar`,
//!   `lib/system.ps1:5-28`).
//! - **PATH editing primitives**: [`add_path()`] / [`remove_path()`] /
//!   [`remove_path_matching()`] mirror upstream `Add-Path` / `Remove-Path`
//!   (`lib/system.ps1:96-149`) so the callers cannot each re-invent the
//!   dedup/order rules.

use std::path::{Path, PathBuf};

use crate::error::Fallible;

pub use windows::{get, set};

/// Scope of persistent environment storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvScope {
    /// Per-user: `HKCU\Environment`.
    User,
    /// Machine-wide (global installs):
    /// `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`.
    Global,
}

/// Get the value of a path-like environment variable.
pub fn get_path_like_env(name: &str, scope: EnvScope) -> Fallible<Vec<PathBuf>> {
    let paths = get(name, scope)?;
    Ok(std::env::split_paths(&paths).collect())
}

/// Prepend `entries` to a path-like environment variable, mirroring upstream
/// `Add-Path` (`lib/system.ps1:96-120`).
///
/// The variable is rewritten only when at least one entry is missing, or when
/// `force` is set. A rewrite always moves every entry to the front (in the
/// given order) and drops the pre-existing copies, which is what makes
/// `-Force` a "re-assert the order" operation rather than a no-op.
///
/// Returns the entries that were written — empty when the variable already
/// held them and `force` is unset — so callers can report the change the way
/// upstream's `Write-Host` does.
pub fn add_path(
    name: &str,
    entries: &[PathBuf],
    scope: EnvScope,
    force: bool,
) -> Fallible<Vec<PathBuf>> {
    if entries.is_empty() {
        // Upstream would rewrite an identical value here; skipping the write
        // keeps a never-set variable from being created as an empty one.
        return Ok(Vec::new());
    }

    let current = get_path_like_env(name, scope)?;
    let Some(updated) = plan_add_path(&current, entries, force) else {
        return Ok(Vec::new());
    };
    set(name, Some(&join_paths(&updated)?), scope)?;
    Ok(entries.to_vec())
}

/// The value [`add_path`] would write, or `None` when the variable already
/// holds an entry and `force` is unset (upstream's `if (!$inPath -or $Force)`).
///
/// Kept separate from the registry access so the ordering and dedup rules are
/// testable without a registry.
fn plan_add_path(current: &[PathBuf], entries: &[PathBuf], force: bool) -> Option<Vec<PathBuf>> {
    let matches = |candidate: &Path| entries.iter().any(|entry| path_eq(candidate, entry));
    if !force && current.iter().any(|candidate| matches(candidate)) {
        return None;
    }

    Some(
        entries
            .iter()
            .cloned()
            .chain(
                current
                    .iter()
                    .filter(|candidate| !matches(candidate))
                    .cloned(),
            )
            .collect(),
    )
}

/// Remove every entry of a path-like environment variable for which
/// `matches` is true, returning the removed entries. Mirrors upstream
/// `Remove-Path` (`lib/system.ps1:122-149`): nothing is written when no entry
/// matched, and an emptied variable is deleted (`Set-EnvVar` with an empty
/// value).
pub fn remove_path_matching(
    name: &str,
    scope: EnvScope,
    matches: impl Fn(&Path) -> bool,
) -> Fallible<Vec<PathBuf>> {
    let current = get_path_like_env(name, scope)?;
    let (removed, kept): (Vec<PathBuf>, Vec<PathBuf>) = current
        .into_iter()
        .partition(|candidate| matches(candidate));
    if removed.is_empty() {
        return Ok(removed);
    }

    if kept.is_empty() {
        set(name, None, scope)?;
    } else {
        set(name, Some(&join_paths(&kept)?), scope)?;
    }
    Ok(removed)
}

/// [`remove_path_matching`] for specific, literal entries
/// (case-insensitive after lexical normalization).
pub fn remove_path(name: &str, entries: &[PathBuf], scope: EnvScope) -> Fallible<Vec<PathBuf>> {
    remove_path_matching(name, scope, |candidate| {
        entries.iter().any(|entry| path_eq(candidate, entry))
    })
}

/// Case-insensitive equality of two path entries after lexical normalization
/// — the literal-value case of upstream's `-like` comparison in
/// `Split-PathLikeEnvVar`.
fn path_eq(a: &Path, b: &Path) -> bool {
    crate::internal::path::normalize_path(a)
        .to_string_lossy()
        .eq_ignore_ascii_case(&crate::internal::path::normalize_path(b).to_string_lossy())
}

/// Join path entries the way upstream's `-join ';'` does, with hok's
/// `join_paths` error for an entry that cannot be represented on `PATH`.
fn join_paths(paths: &[PathBuf]) -> Fallible<std::ffi::OsString> {
    std::env::join_paths(paths).map_err(|e| crate::Error::Custom(e.to_string()))
}

mod windows {
    use std::ffi::OsString;
    // Only the (non-test) UTF-16 encoder below needs `encode_wide`.
    #[cfg(not(test))]
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    // Only the (non-test) write path below needs these.
    #[cfg(not(test))]
    use winreg::RegValue;
    #[cfg(not(test))]
    use winreg::enums::RegType;

    use crate::error::Fallible;
    use crate::internal::env::EnvScope;

    /// `HKEY_CURRENT_USER` registry key handle.
    ///
    /// `RegKey` wraps a raw handle and is neither `Send` nor `Sync` in winreg
    /// 0.56, so the predefined handle is wrapped on demand instead of being
    /// cached in a `static`. Constructing it performs no registry access.
    fn hkcu() -> RegKey {
        RegKey::predef(HKEY_CURRENT_USER)
    }

    /// `HKEY_LOCAL_MACHINE` registry key handle (see [`hkcu`]).
    fn hklm() -> RegKey {
        RegKey::predef(HKEY_LOCAL_MACHINE)
    }

    /// Registry path of the machine-wide environment variables.
    const GLOBAL_ENV_KEY: &str = "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment";

    /// Open the `Environment` subkey for reading.
    fn open_env_key(scope: EnvScope) -> Fallible<RegKey> {
        match scope {
            EnvScope::User => Ok(hkcu().open_subkey(Path::new("Environment"))?),
            EnvScope::Global => Ok(hklm().open_subkey(Path::new(GLOBAL_ENV_KEY))?),
        }
    }

    /// Open the `Environment` subkey for writing, creating it when missing.
    /// Machine-wide access fails with an explicit error unless the process
    /// has administrator privileges.
    #[cfg(not(test))]
    fn create_env_key(scope: EnvScope) -> Fallible<RegKey> {
        match scope {
            EnvScope::User => {
                let (env, _) = hkcu().create_subkey(Path::new("Environment"))?;
                Ok(env)
            }
            EnvScope::Global => {
                let (env, _) = hklm().create_subkey(Path::new(GLOBAL_ENV_KEY)).map_err(|e| {
                    let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
                        " — global installs require administrator privileges"
                    } else {
                        ""
                    };
                    crate::Error::Custom(format!(
                        "cannot open machine-wide environment variables (HKLM\\{GLOBAL_ENV_KEY}): {e}{hint}"
                    ))
                })?;
                Ok(env)
            }
        }
    }

    /// Get the value of an environment variable.
    /// Returns an empty string if the variable is not set.
    pub fn get(key: &str, scope: EnvScope) -> Fallible<OsString> {
        let env = open_env_key(scope)?;
        match env.get_value(key) {
            Ok(value) => Ok(value),
            // Scoop's Get-EnvVar returns $null for unset keys. Treat a missing
            // value as empty so PATH reads don't fail on fresh accounts that
            // never had a user-scope PATH in the registry.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(OsString::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Set the value of an environment variable, preserving/selecting the
    /// registry value type the way Scoop's `Set-EnvVar` does:
    /// - value containing `%` → `REG_EXPAND_SZ`
    /// - existing value → keep its current type
    /// - otherwise → `REG_SZ`
    ///
    /// If `value` is `None`, the variable is deleted (missing keys are ignored).
    /// A successful write is followed by [`publish_env_change`][1], like
    /// upstream's `Set-EnvVar` → `Publish-EnvVar` (`lib/system.ps1:73`).
    ///
    /// [1]: crate::internal::os::publish_env_change
    pub fn set(key: &str, value: Option<&OsString>, scope: EnvScope) -> Fallible<()> {
        // The crate's own test suite must never mutate the machine's real
        // environment: shim-generation tests (and the install pipeline tests
        // that reach them) run through code paths that persist PATH entries.
        // Under `cfg(test)` the write is therefore a no-op, while `get` still
        // reads for real so the read paths stay exercised. The behaviour of
        // the write itself is left to the CLI, which is compiled without
        // `cfg(test)`.
        #[cfg(test)]
        {
            let _ = (key, value, scope);
            Ok(())
        }

        #[cfg(not(test))]
        {
            set_registry(key, value, scope)?;
            crate::internal::os::publish_env_change();
            Ok(())
        }
    }

    /// The registry half of [`set`]: write or delete the value, selecting the
    /// registry type as upstream `Set-EnvVar` does.
    #[cfg(not(test))]
    fn set_registry(key: &str, value: Option<&OsString>, scope: EnvScope) -> Fallible<()> {
        let env = create_env_key(scope)?;

        match value {
            Some(value) => {
                let vtype = if value.to_string_lossy().contains('%') {
                    RegType::REG_EXPAND_SZ
                } else if let Ok(existing) = env.get_raw_value(key) {
                    existing.vtype
                } else {
                    RegType::REG_SZ
                };
                let raw = RegValue {
                    bytes: to_utf16_bytes(value).into(),
                    vtype,
                };
                env.set_raw_value(key, &raw)?;
            }
            None => {
                // ignore error of deleting non-existent value
                let _ = env.delete_value(key);
            }
        }
        Ok(())
    }

    /// Encode an `OsString` as UTF-16LE bytes with a trailing null, matching
    /// winreg's own string encoding (`to_utf16` + `v16_to_v8`).
    #[cfg(not(test))]
    fn to_utf16_bytes(s: &OsString) -> Vec<u8> {
        let words: Vec<u16> = s.encode_wide().chain(Some(0)).collect();
        // Emit UTF-16LE bytes (little-endian u16 to u8 pairs), matching the
        // byte layout winreg produces for a `RegValue` (`v16_to_v8`).
        let mut bytes = Vec::with_capacity(words.len() * 2);
        for w in words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// A variable without any of the entries gets them prepended in order;
    /// one that already holds an entry is left alone unless `force` is set,
    /// and with `force` the entry moves to the front instead of duplicating.
    #[test]
    fn plan_add_path_mirrors_upstream_add_path() {
        let current = vec![p(r"C:\Windows"), p(r"C:\Tools")];

        // Nothing present → prepend, keeping the caller's order.
        assert_eq!(
            plan_add_path(&current, &[p(r"C:\scoop\shims")], false),
            Some(vec![p(r"C:\scoop\shims"), p(r"C:\Windows"), p(r"C:\Tools")])
        );

        // Already present, no force → no write at all (upstream's `$inPath`).
        assert_eq!(plan_add_path(&current, &[p(r"C:\Windows")], false), None);

        // Already present, force → re-asserted at the front, no duplicate.
        assert_eq!(
            plan_add_path(&current, &[p(r"C:\Windows")], true),
            Some(vec![p(r"C:\Windows"), p(r"C:\Tools")])
        );

        // Multi-entry force: new entries first, existing copies dropped.
        assert_eq!(
            plan_add_path(&current, &[p(r"C:\A"), p(r"C:\Windows")], true),
            Some(vec![p(r"C:\A"), p(r"C:\Windows"), p(r"C:\Tools")])
        );
    }

    /// The `-like` comparison upstream uses is case-insensitive, and both
    /// sides are normalized so a redundant separator does not defeat it.
    #[test]
    fn path_eq_is_case_insensitive_and_normalized() {
        assert!(path_eq(
            Path::new(r"C:\Scoop\Shims"),
            Path::new(r"c:\scoop\shims")
        ));
        assert!(path_eq(
            Path::new(r"C:\scoop\\shims\"),
            Path::new(r"C:\scoop\shims")
        ));
        assert!(path_eq(
            Path::new(r"C:\scoop\a\..\shims"),
            Path::new(r"C:\scoop\shims")
        ));
        assert!(!path_eq(
            Path::new(r"C:\scoop\shims2"),
            Path::new(r"C:\scoop\shims")
        ));
    }
}
