//! Environment variable handling for package install/removal.
//!
//! - **Add**: [`add()`] applies `env_set` and `env_add_path` from the
//!   manifest during installation — mirroring Scoop's `env_add_path` /
//!   `env_set` install hooks (`lib/install.ps1`).
//! - **Remove**: [`remove()`] undoes them during uninstall/cleanup. Path
//!   entries are matched case-insensitively against both the default `PATH`
//!   and the isolated env var, mirroring Scoop's `env_rm_path`.
//!
//! # Design
//!
//! - **Uses internal env module**: Delegates to [`internal::env`] for
//!   the actual Windows Registry operations.
//! - **Isolated path support**: Respects Scoop's `use_isolated_path`
//!   config, which can use a custom env var name instead of `PATH`.
//! - **Event emission**: Fires `PackageEnvPathAddStart/Done`,
//!   `PackageEnvVarSet` (per variable, carrying the expanded value) and
//!   `PackageEnvPathRemoveStart/Done`, `PackageEnvVarRemove` (per variable) —
//!   in Scoop's order (path entries first, then variables), for the event loop.
//!   Upstream prints one line per variable unconditionally (lib/install.ps1:337
//!   and :348), which is why the variable events carry their own payload rather
//!   than being coarse start/done markers.
//! - **`$dir` expansion**: `env_set` values go through the same
//!   installer-variable expansion as `installer.args` (via
//!   [`expand_scoop_vars`](crate::package::operations::expand_scoop_vars)),
//!   covering the common `$dir` / `$persist_dir` / `$scoopdir`-style tokens
//!   that Scoop's `ExpandString` handles.
//! - **Global support**: In global mode ([`Session::is_global`]) paths are
//!   resolved via `effective_root_path()` and variables are written to the
//!   machine-wide hive (`HKLM\...\Session Manager\Environment`), which
//!   requires administrator privileges.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::{
    Error, Event, Session, config,
    error::Fallible,
    internal,
    internal::env::EnvScope,
    package::operations::expand_scoop_vars,
    package::{Manifest, Package},
};

/// Apply all environment variable definitions of a given package.
///
/// Mirrors Scoop's `env_add_path` + `env_set` install hooks:
/// - `env_add_path` entries are prepended to the (possibly isolated) PATH
///   env var, deduplicated case-insensitively, preserving manifest order.
/// - `env_set` entries are written to the registry, with `$dir`-style
///   variables expanded first.
pub fn add(session: &Session, package: &Package) -> Fallible<()> {
    let scope = if session.is_global() {
        EnvScope::Global
    } else {
        EnvScope::User
    };
    let config = session.config();
    let app_path = session.app_dir(package.name());
    let version = package.effective_version();
    let version = session.current_dir_name(&version);
    let working_dir = app_path.join(version);

    // Add environment path (Scoop order: env_add_path first, then env_set)
    if let Some(env_add_path) = package.manifest().env_add_path() {
        require_env_privileges(session, package)?;
        let env_path_name = isolated_env_var_name(&config);
        let app_dir = app_path.join(version);

        // Under an isolated path the app dirs live in a variable ordinary
        // processes do not read, so `PATH` itself must carry a reference to
        // it — upstream adds the literal `%<VAR>%` first
        // (`lib/install.ps1:313-315`).
        if env_path_name != "PATH" {
            let reference = [PathBuf::from(format!("%{env_path_name}%"))];
            let injected = internal::env::add_path("PATH", &reference, scope, false)?;
            announce_path_additions(session, &injected);
        }

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageEnvPathAddStart);
        }

        // Upstream passes `-Force`, so an entry that is already present is
        // re-asserted at the front instead of being skipped
        // (`lib/install.ps1:317`).
        let entries = env_add_path_entries(&env_add_path, &app_dir);
        let added = internal::env::add_path(&env_path_name, &entries, scope, true)?;
        announce_path_additions(session, &added);

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageEnvPathAddDone);
        }
    }

    // Set environment variables
    if let Some(env_set) = package.manifest().env_set() {
        require_env_privileges(session, package)?;
        let global = session.is_global();

        for (key, value) in env_set {
            let expanded = expand_scoop_vars(&[value.as_str()], session, package, &working_dir, "");
            // Upstream resolves the value through `ExpandString`
            // (`lib/install.ps1:336`), which also expands `$env:NAME`
            // references inside it.
            let expanded = expand_env_vars(&expanded[0]);
            if let Some(tx) = session.emitter() {
                let _ = tx.try_send(Event::PackageEnvVarSet {
                    name: key.clone(),
                    value: expanded.clone(),
                    global,
                });
            }
            internal::env::set(key, Some(&OsString::from(expanded)), scope)?;
        }
    }

    Ok(())
}

/// Unset all environment variables defined by a given package.
pub fn remove(session: &Session, package: &Package) -> Fallible<()> {
    assert!(package.is_installed());

    let version = session.current_dir_name(package.installed_version().unwrap());

    remove_impl(session, package, package.manifest(), version)
}

/// Remove the env entries described by a specific manifest + version dir.
///
/// Used by the upgrade path to clean up the **old** manifest's entries
/// before the new version is installed (mirrors `scoop-update.ps1`, which
/// runs `env_rm_path`/`env_rm` against `$old_manifest`).
pub(crate) fn remove_with_manifest(
    session: &Session,
    package: &Package,
    manifest: &Manifest,
    version: &str,
) -> Fallible<()> {
    remove_impl(session, package, manifest, version)
}

fn remove_impl(
    session: &Session,
    package: &Package,
    manifest: &Manifest,
    version: &str,
) -> Fallible<()> {
    let scope = if session.is_global() {
        EnvScope::Global
    } else {
        EnvScope::User
    };

    // Remove environment path (Scoop order: env_rm_path first, then env_rm)
    if let Some(env_add_path) = manifest.env_add_path() {
        require_env_privileges(session, package)?;
        let config = session.config();
        let env_path_name = isolated_env_var_name(&config);
        let app_path = session.app_dir(package.name());

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageEnvPathRemoveStart);
        }

        // The same `env_add_path_entries` filtering as the install side:
        // upstream computes the paths identically in `env_rm_path`
        // (`lib/install.ps1:325`), so an entry the install never wrote can
        // never be removed.
        let env_add_path = env_add_path_entries(&env_add_path, &app_path.join(version));

        // Mirrors Scoop's `env_rm_path`: always clean the default `PATH`,
        // and also the isolated env var when it differs (USE_ISOLATED_PATH).
        let mut targets = vec!["PATH".to_owned()];
        if env_path_name != "PATH" {
            targets.push(env_path_name);
        }

        for target in targets {
            internal::env::remove_path(&target, &env_add_path, scope)?;
        }

        if let Some(tx) = session.emitter() {
            let _ = tx.try_send(Event::PackageEnvPathRemoveDone);
        }
    }

    // Unset environment variables
    if let Some(env_set) = manifest.env_set() {
        require_env_privileges(session, package)?;
        let global = session.is_global();

        for key in env_set.keys() {
            if let Some(tx) = session.emitter() {
                let _ = tx.try_send(Event::PackageEnvVarRemove {
                    name: key.clone(),
                    global,
                });
            }
            internal::env::set(key, None, scope)?;
        }
    }

    Ok(())
}

/// Global env writes require administrator privileges; this gate only runs
/// when the manifest actually has env entries to apply.
fn require_env_privileges(session: &Session, package: &Package) -> Fallible<()> {
    if session.is_global() && !session.is_admin() {
        return Err(Error::Custom(format!(
            "cannot modify environment variables for global install of '{}': \
             administrator privileges required",
            package.name()
        )));
    }
    Ok(())
}

/// Remove installer-added PATH entries pointing at the install directory,
/// mirroring upstream Scoop's `ensure_install_dir_not_in_path`
/// (lib/install.ps1). Runs right after the installer, undoing installers
/// that add the app directory (or a subdirectory of it) to `PATH`.
///
/// - Entries removed from the user (or global, for `-g`) PATH are written
///   back with a notice.
/// - For non-global installs, a machine-scope (system) PATH match is only
///   warned about — removing it would require administrator privileges.
pub fn ensure_install_dir_not_in_path(
    session: &Session,
    install_dir: &std::path::Path,
) -> Fallible<()> {
    let scope = if session.is_global() {
        EnvScope::Global
    } else {
        EnvScope::User
    };

    let removed =
        internal::env::remove_path_matching("PATH", scope, |p| is_in_dir(install_dir, p))?;
    for p in &removed {
        session
            .output()
            .info(hok_i18n::t!("cmd.installer_added_path", path = p.display()));
    }

    if !session.is_global()
        && let Ok(sys_paths) = internal::env::get_path_like_env("PATH", EnvScope::Global)
        && let Some(p) = sys_paths.iter().find(|p| is_in_dir(install_dir, p))
    {
        session.output().warn(hok_i18n::t!(
            "cmd.installer_added_system_path",
            path = p.display()
        ));
    }

    Ok(())
}

// ─── PATH helpers shared by the env hooks and `config set` ─────────────────

/// The environment variable that receives app paths, derived from
/// `use_isolated_path` (upstream `$scoopPathEnvVar`, `lib/core.ps1:1388-1392`):
/// `PATH` when unset/off, `SCOOP_PATH` when `true`, otherwise the configured
/// name (which hok stores lower-cased; Windows variable names are
/// case-insensitive).
fn isolated_env_var_name(config: &config::Config) -> String {
    match config.use_isolated_path() {
        Some(config::IsolatedPath::Named(name)) => name.to_owned(),
        Some(config::IsolatedPath::Boolean(true)) => "SCOOP_PATH".to_owned(),
        _ => "PATH".to_owned(),
    }
}

/// [`isolated_env_var_name`] from a raw `use_isolated_path` value read back
/// from the config file (rendered as a string); an empty or absent value means
/// "off". Used for the *previous* value, which the migration needs.
fn isolated_env_var_name_of(value: Option<&str>) -> String {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return "PATH".to_owned();
    };
    match value.parse::<config::IsolatedPath>() {
        Ok(config::IsolatedPath::Named(name)) => name,
        Ok(config::IsolatedPath::Boolean(true)) => "SCOOP_PATH".to_owned(),
        _ => "PATH".to_owned(),
    }
}

/// Whether `check` is `dir` itself or lives under it, mirroring upstream
/// `is_in_dir` (`lib/core.ps1`): both sides are lexically normalized and
/// compared case-insensitively, and a child must be separated by a directory
/// separator (so `<dir>2` does not count as inside `<dir>`).
fn is_in_dir(dir: &Path, check: &Path) -> bool {
    let dir = internal::path::normalize_path(dir)
        .to_string_lossy()
        .to_lowercase();
    let check = internal::path::normalize_path(check)
        .to_string_lossy()
        .to_lowercase();
    check == dir || check.starts_with(&format!("{}\\", dir.trim_end_matches('\\')))
}

/// The PATH entries a manifest's `env_add_path` describes, exactly as upstream
/// computes them (`lib/install.ps1:316`): empty entries are dropped, the rest
/// are resolved against the install dir, and anything that lands outside that
/// dir is rejected.
fn env_add_path_entries(entries: &[&str], dir: &Path) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|entry| !entry.is_empty())
        .map(|entry| internal::path::normalize_path(dir.join(entry)))
        .filter(|entry| is_in_dir(dir, entry))
        .collect()
}

/// Report each path an `Add-Path` call wrote, mirroring upstream's
/// unconditional `Write-Host "Adding <path> to your path."`
/// (`lib/system.ps1:108-112`). Callers that pass upstream's `-Quiet` simply
/// pass an empty slice.
pub(crate) fn announce_path_additions(session: &Session, added: &[PathBuf]) {
    let global = session.is_global();
    for path in added {
        let message = if global {
            hok_i18n::t!("cmd.path_added_global", path = path.display())
        } else {
            hok_i18n::t!("cmd.path_added", path = path.display())
        };
        session.output().info(message);
    }
}

// ─── `config set` side effects (upstream `Complete-ConfigChange`) ──────────

/// Apply the side effects a `config set` has beyond writing the file,
/// mirroring upstream `Complete-ConfigChange` (`lib/core.ps1:162-235`).
///
/// `value` is the raw value the user set (empty = unset) and `old_value` the
/// rendered value from before the write, because the migration depends on
/// which variable was in use *before* the switch.
///
/// - `use_isolated_path`: move the app-path entries between `PATH` and the
///   isolated variable, adding/removing the `%<VAR>%` reference in `PATH` as
///   needed. The user scope is always handled; the machine scope only with
///   administrator rights (upstream's `is_admin` guard).
/// - `use_sqlite_cache = true`: build the SQLite cache now (`Set-ScoopDB`).
///
/// This is an inherent method rather than a free function on purpose: the
/// only caller is the CLI, and `libscoop`'s facade (`lib.rs`) is owned by a
/// parallel change, so a new `pub use` cannot be added here.
impl Session {
    pub fn complete_config_change(
        &self,
        key: &str,
        value: &str,
        old_value: Option<&str>,
    ) -> Fallible<()> {
        match key {
            "use_isolated_path" => {
                let current = isolated_env_var_name_of(old_value);
                let new = isolated_env_var_name(&self.config());
                complete_isolated_path_change(self, &current, &new)
            }
            "use_sqlite_cache" if value == "true" => {
                self.output().info(hok_i18n::t!("cmd.sqlite_cache_init"));
                let conn = crate::package::manifest_cache::open(self)?;
                crate::package::manifest_cache::populate(&conn, self)
            }
            _ => Ok(()),
        }
    }
}

/// The `use_isolated_path` half of [`complete_config_change`]: turn isolation
/// off (move the entries back into `PATH`, drop the variable) or on (move the
/// `<root>\apps\*` entries into the new variable and reference it from
/// `PATH`).
fn complete_isolated_path_change(session: &Session, current: &str, new: &str) -> Fallible<()> {
    if current.eq_ignore_ascii_case(new) {
        // Upstream compares the raw config values, so `unset` → `false` (or
        // any two spellings of the same variable) still runs the migration —
        // and its "turn off" branch deletes the variable it resolved, which
        // for `PATH` would delete the user's whole PATH. Comparing the
        // resolved variable name avoids that.
        return Ok(());
    }

    let config = session.config();
    if new.eq_ignore_ascii_case("PATH") {
        session.output().info(hok_i18n::t!("cmd.isolated_path_off"));
        turn_isolated_path_off(current, EnvScope::User)?;
        if session.is_admin() {
            turn_isolated_path_off(current, EnvScope::Global)?;
        }
    } else {
        session
            .output()
            .info(hok_i18n::t!("cmd.isolated_path_on", var = new));
        turn_isolated_path_on(
            current,
            new,
            EnvScope::User,
            &config.root_path().join("apps"),
        )?;
        if session.is_admin() {
            turn_isolated_path_on(
                current,
                new,
                EnvScope::Global,
                &config.global_path().join("apps"),
            )?;
        }
    }
    Ok(())
}

/// Move a variable's entries back into `PATH`, remove its `%<VAR>%`
/// reference and delete the variable (upstream's "turn off" branch).
fn turn_isolated_path_off(current: &str, scope: EnvScope) -> Fallible<()> {
    let moved = internal::env::get_path_like_env(current, scope)?;
    if moved.is_empty() {
        return Ok(());
    }

    internal::env::add_path("PATH", &moved, scope, false)?;
    let reference = [PathBuf::from(format!("%{current}%"))];
    internal::env::remove_path("PATH", &reference, scope)?;
    internal::env::set(current, None, scope)
}

/// Move every `<apps_root>\*` entry of `current` into `new`, reference `new`
/// from `PATH`, and — when the old variable was not `PATH` itself — drop the
/// now-unused variable (upstream's "turn on" branch).
fn turn_isolated_path_on(
    current: &str,
    new: &str,
    scope: EnvScope,
    apps_root: &Path,
) -> Fallible<()> {
    let prefix = format!(
        "{}\\",
        internal::path::normalize_path(apps_root)
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_lowercase()
    );
    let moved = internal::env::remove_path_matching(current, scope, |candidate| {
        internal::path::normalize_path(candidate)
            .to_string_lossy()
            .to_lowercase()
            .starts_with(&prefix)
    })?;
    if moved.is_empty() {
        return Ok(());
    }

    internal::env::add_path(new, &moved, scope, false)?;
    let reference = [PathBuf::from(format!("%{new}%"))];
    internal::env::add_path("PATH", &reference, scope, false)?;
    if !current.eq_ignore_ascii_case("PATH") {
        let old_reference = [PathBuf::from(format!("%{current}%"))];
        internal::env::remove_path("PATH", &old_reference, scope)?;
        internal::env::set(current, None, scope)?;
    }
    Ok(())
}

// ─── `$env:NAME` expansion for `env_set` ──────────────────────────────────

/// Expand `$env:NAME` and `${env:NAME}` references in an `env_set` value, the
/// part of PowerShell's `ExpandString` (`lib/install.ps1:336`) that values
/// actually rely on. A reference to an unset variable expands to the empty
/// string, as it does in PowerShell; anything that is not a well-formed
/// reference is left verbatim.
fn expand_env_vars(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        if value.as_bytes()[index] == b'$'
            && let Some((name, next)) = env_reference_at(value, index)
        {
            out.push_str(&std::env::var(&name).unwrap_or_default());
            index = next;
            continue;
        }
        let ch = value[index..].chars().next().unwrap_or_default();
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// The `$env:NAME`/`${env:NAME}` reference starting at `start` (which must be
/// a `$`), as `(name, index just past the reference)`.
fn env_reference_at(value: &str, start: usize) -> Option<(String, usize)> {
    let rest = &value[start + 1..];
    let (reference, consumed) = if let Some(braced) = rest.strip_prefix('{') {
        let close = braced.find('}')?;
        (&braced[..close], close + 2)
    } else {
        // `$env:NAME` ends at the first character a variable name cannot
        // contain; `:` is kept so the `env` scope itself survives the scan.
        let end = rest
            .char_indices()
            .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_' || *ch == ':'))
            .map(|(index, _)| index)
            .unwrap_or(rest.len());
        (&rest[..end], end)
    };

    let (scope, name) = reference.split_once(':')?;
    if !scope.eq_ignore_ascii_case("env") || name.is_empty() {
        return None;
    }
    Some((name.to_owned(), start + 1 + consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `env_set` values go through `$env:NAME` expansion (upstream's
    /// `ExpandString`); unset names expand to nothing and everything that is
    /// not a well-formed reference stays verbatim.
    #[test]
    fn expand_env_vars_resolves_env_references() {
        assert_eq!(
            expand_env_vars("x=$env:PATH"),
            format!("x={}", std::env::var("PATH").unwrap_or_default())
        );
        assert_eq!(
            expand_env_vars("x=${env:PATH}y"),
            format!("x={}y", std::env::var("PATH").unwrap_or_default())
        );
        // Case-insensitive scope and name, like PowerShell variable names.
        assert_eq!(
            expand_env_vars("$ENV:PATH"),
            std::env::var("PATH").unwrap_or_default()
        );

        // Unset → empty (PowerShell behaves the same), not left verbatim.
        assert_eq!(expand_env_vars("[$env:HOK_UNSET_TEST_VAR_9B2]"), "[]");

        // Not a reference: no colon, empty name, or not the `env` scope.
        assert_eq!(expand_env_vars("100%"), "100%");
        assert_eq!(expand_env_vars("$env:"), "$env:");
        assert_eq!(expand_env_vars("${env:}"), "${env:}");
        assert_eq!(expand_env_vars("$other:PATH"), "$other:PATH");
        assert_eq!(expand_env_vars("$PATH"), "$PATH");
    }

    /// The `env_add_path` entry list is filtered the way upstream does it:
    /// empty entries dropped, entries resolved against the install dir, and
    /// anything escaping that dir rejected.
    #[test]
    fn env_add_path_entries_filters_to_the_install_dir() {
        let dir = Path::new(r"C:\scoop\apps\foo\current");
        assert_eq!(
            env_add_path_entries(&["bin", "sub\\deep", "", "..\\..\\evil"], dir),
            vec![
                PathBuf::from(r"C:\scoop\apps\foo\current\bin"),
                PathBuf::from(r"C:\scoop\apps\foo\current\sub\deep"),
            ]
        );
        // A path that normalizes back out of the dir is rejected, but the
        // dir itself and `dir\..`-relative forms that stay inside are kept.
        assert_eq!(
            env_add_path_entries(&["..\\current\\bin"], dir),
            vec![PathBuf::from(r"C:\scoop\apps\foo\current\bin")]
        );
        assert!(env_add_path_entries(&["..\\other"], dir).is_empty());
    }

    /// `is_in_dir` is the upstream `is_in_dir` boundary: the dir itself
    /// counts, a child must be separated by a separator, and the comparison
    /// ignores case.
    #[test]
    fn is_in_dir_matches_upstream_boundaries() {
        let dir = Path::new(r"C:\scoop\apps\foo\current");
        assert!(is_in_dir(dir, dir));
        assert!(is_in_dir(dir, Path::new(r"c:\SCOOP\apps\foo\current\bin")));
        assert!(is_in_dir(
            dir,
            Path::new(r"C:\scoop\apps\foo\current\bin\..")
        ));
        // Same prefix, different component.
        assert!(!is_in_dir(dir, Path::new(r"C:\scoop\apps\foo\current2")));
        assert!(!is_in_dir(dir, Path::new(r"C:\scoop\apps\foo")));
    }

    /// `use_isolated_path` maps to the environment variable upstream's
    /// `scoopPathEnvVar` would name: `PATH` off/unset, `SCOOP_PATH` for
    /// `true`, the configured name otherwise.
    #[test]
    fn isolated_env_var_name_of_matches_config_semantics() {
        assert_eq!(isolated_env_var_name_of(None), "PATH");
        assert_eq!(isolated_env_var_name_of(Some("")), "PATH");
        assert_eq!(isolated_env_var_name_of(Some("false")), "PATH");
        assert_eq!(isolated_env_var_name_of(Some("true")), "SCOOP_PATH");
        assert_eq!(isolated_env_var_name_of(Some("scoop_path")), "scoop_path");
    }
}
