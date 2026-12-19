//! Install / upgrade pipeline of the sync transaction.
//!
//! This module contains the install flow — download, integrity check,
//! extraction, shim/shortcut creation, persist-linking, and script
//! execution — split out of [`super`] (`sync.rs`). It is a private
//! sub-module of `sync`; the entry point is re-exported by `sync.rs`.

use std::io::IsTerminal;
use tracing::debug;

use crate::package::{
    InstallInfo, Package, download, install_state, manifest_source, operations, query, resolve,
};
use crate::{
    Error, Event, QueryOption, Session, constant::ISOLATED_PACKAGE_BUCKET, env, error::Fallible,
    internal, persist, psmodule, shim, shortcut,
};

use super::{SyncOption, Transaction, confirm_transaction, should_gate};

/// Emit a verbose lifecycle step marker for the current package commit.
///
/// The frontend only renders these when verbose step output (`-v`) is on, so
/// emitting them unconditionally keeps the library agnostic to verbosity while
/// default stdout stays minimal. `object` carries the concrete target of the
/// step (hook token, installer file, shim name, path, ...) or `None` for
/// phrase-only steps.
pub(super) fn emit_step(
    session: &Session,
    name: &str,
    kind: crate::event::PackageStepKind,
    object: Option<String>,
) {
    if let Some(tx) = session.emitter() {
        let _ = tx.send(Event::PackageStep {
            name: name.to_owned(),
            kind,
            object,
        });
    }
}

/// Scoop-style shim display names for `manifest.bin`, mirroring `Shim::new`
/// (`[target, name, args...]` → `name`; bare `[target]` → target basename
/// without extension). Used only to describe what `shim::add` is about to do.
pub(super) fn shim_display_names(pkg: &Package) -> Vec<String> {
    pkg.manifest()
        .bin()
        .into_iter()
        .flatten()
        .filter(|d| !d.is_empty())
        .map(|d| {
            if d.len() == 1 {
                internal::path::leaf_base(d[0]).unwrap_or(d[0]).to_owned()
            } else {
                d[1].to_owned()
            }
        })
        .collect()
}

/// Whether an object list is empty (so callers can omit a phrase-only step).
pub(super) fn joined_or_none(items: Vec<String>) -> Option<String> {
    if items.is_empty() {
        None
    } else {
        Some(items.join(", "))
    }
}

/// Start-menu display names for `manifest.shortcuts` (the `[1]` element of
/// each entry, mirroring `shortcut::add`). Used to describe what the shortcut
/// step is about to create/remove.
pub(super) fn shortcut_display_names(pkg: &Package) -> Vec<String> {
    pkg.manifest()
        .shortcuts()
        .into_iter()
        .flatten()
        .filter(|s| s.len() > 1)
        .map(|s| s[1].to_owned())
        .collect()
}

/// Display name of a package's `psmodule` (mirroring `psmodule::add`).
pub(super) fn psmodule_display_name(pkg: &Package) -> Option<String> {
    pkg.manifest().psmodule().map(|m| m.name().to_owned())
}

/// Sync operation: install and/or upgrade packages.
pub async fn install(session: &Session, queries: &[&str], options: &[SyncOption]) -> Fallible<()> {
    let mut packages = vec![];

    let only_upgrade = options.contains(&SyncOption::OnlyUpgrade);
    let force = options.contains(&SyncOption::Force);
    let ignore_failures = options.contains(&SyncOption::IgnoreFailures);

    if only_upgrade {
        // Named packages must already be installed. The Upgradable filter
        // below would otherwise silently treat a nonexistent package (or a
        // mistyped bucket/name separator) as "nothing to do" and report
        // "all apps are up to date".
        //
        // Use the same (regex substring) matching as the Upgradable query
        // below — not Explicit — so queries like `update gcc` that match an
        // installed `gcc-libs` keep working.
        for &q in queries {
            if q == "*" {
                continue;
            }
            let matched = query::query_installed(session, &[q], &[])?;
            if matched.is_empty() {
                // A broken/partial install (app dir exists but `current`/
                // manifest/install are missing) cannot be updated — mirror
                // Scoop (`scoop-update.ps1`: `app_status.installed` is false
                // for a broken install, so it is skipped with the message
                // "Please reinstall it or fix the manifest." instead of being
                // updated). Warn and skip rather than hard-erroring, so the
                // user is told how to recover.
                let broken = query::query_installed(session, &[q], &[QueryOption::Broken])?;
                if !broken.is_empty() {
                    session
                        .output()
                        .warn(hok_i18n::t!("cmd.not_installed_correctly", name = q));
                    continue;
                }
                // Not installed at all: Scoop's Confirm-InstallationStatus
                // reports it and drops the app from the batch
                // (`lib/core.ps1:1084-1121`); the command still exits 0
                // (`scoop-update.ps1:424-427,468`).
                session
                    .output()
                    .error(hok_i18n::t!("cmd.not_installed", name = q));
                continue;
            }
        }

        // Without Force, only packages with an upgradable reference are
        // taken; with Force every installed package is reinstalled at its
        // current version (matching `scoop update --force`).
        packages = if force {
            query::query_installed(session, queries, &[])?
        } else {
            query::query_installed(session, queries, &[QueryOption::Upgradable])?
        };

        // Replace the packages with their upgradable references.
        // Packages without an upgradable version are skipped (filter_map).
        packages = packages
            .into_iter()
            .filter_map(|p| {
                if force {
                    return Some(p);
                }
                let upgradable = p.upgradable().cloned();
                if upgradable.is_none() {
                    debug!(
                        "package '{}' has no upgradable reference, skipping",
                        p.name()
                    );
                }
                upgradable
            })
            .collect::<Vec<_>>();
    } else {
        // Split queries into isolated installs (URL / local path / `@version`)
        // and regular bucket queries. Isolated installs resolve their manifest
        // directly (upstream `Get-Manifest` + `generate_user_manifest`) and are
        // installed under the `__isolated__` bucket; regular queries keep the
        // bucket-scan matching below.
        let mut isolated: Vec<Package> = Vec::new();
        let mut regular: Vec<&str> = Vec::new();

        for &query in queries {
            match manifest_source::resolve_isolated_query(session, query).await {
                Ok(Some(p)) => {
                    if !isolated.contains(&p) {
                        isolated.push(p);
                    }
                }
                Ok(None) => regular.push(query),
                Err(e) => {
                    if ignore_failures {
                        session.output().error(hok_i18n::t!(
                            "cmd.failed_resolve",
                            query = query,
                            error = e
                        ));
                        continue;
                    }
                    return Err(e);
                }
            }
        }

        // Regular bucket queries: exact-match against the synced scan.
        // Operation-class: read manifests fresh from the bucket files (never
        // the cache) so install acts on the authoritative, up-to-date manifest.
        let synced = if regular.is_empty() {
            vec![]
        } else {
            query::query_synced_files(session, &regular, &[])?
        };

        for &query in &regular {
            let mut matched = synced
                .iter()
                .filter(|p| p.matches_bucket_query(query))
                .cloned()
                .collect::<Vec<_>>();

            // Debug: log how many synced packages for diagnosis
            debug!(
                "query '{}': {} synced packages, {} exact matches",
                query,
                synced.len(),
                matched.len()
            );

            match matched.len() {
                0 => {
                    if ignore_failures {
                        session.output().error(hok_i18n::t!(
                            "cmd.failed_resolve",
                            query = query,
                            error = Error::PackageNotFound(query.to_owned())
                        ));
                        continue;
                    }
                    return Err(Error::PackageNotFound(query.to_owned()));
                }
                1 => {
                    let p = matched.pop().unwrap();

                    if p.is_held() {
                        // An installed, held app: this install would upgrade it,
                        // which is what the hold forbids. Report the skip
                        // instead of returning nothing to the frontend.
                        session.output().warn(hok_i18n::t!(
                            "cmd.held_install_skip",
                            name = p.name(),
                            version = p.installed_version().unwrap_or(p.version())
                        ));
                        continue;
                    }

                    if !packages.contains(&p) {
                        packages.push(p);
                    }
                }
                _ => {
                    if let Some(held) = matched.iter().find(|p| p.is_held()) {
                        session.output().warn(hok_i18n::t!(
                            "cmd.held_install_skip",
                            name = held.name(),
                            version = held.installed_version().unwrap_or(held.version())
                        ));
                        continue;
                    }

                    if let Err(e) = resolve::select_candidate(
                        session,
                        &mut matched,
                        options.contains(&SyncOption::AssumeYes),
                    )
                    .await
                    {
                        if ignore_failures {
                            session.output().error(hok_i18n::t!(
                                "cmd.failed_resolve",
                                query = query,
                                error = e
                            ));
                            continue;
                        }
                        return Err(e);
                    }
                    let p = matched.pop().unwrap();
                    if !packages.contains(&p) {
                        packages.push(p);
                    }
                }
            }
        }

        packages.extend(isolated);
    };

    if packages.is_empty() {
        return Ok(());
    }

    let transaction = Transaction::default();

    let no_dependencies = options.contains(&SyncOption::NoDependencies);
    if !no_dependencies {
        resolve::resolve_dependencies(
            session,
            &mut packages,
            ignore_failures,
            options.contains(&SyncOption::AssumeYes),
        )
        .await?;
    }

    let (installed, installable): (Vec<_>, Vec<_>) =
        packages.into_iter().partition(|p| p.is_installed());

    let (upgradable, replaceable): (Vec<_>, Vec<_>) = installed
        .into_iter()
        .partition(|p| p.is_strictly_installed());

    // Filter out apps that are still running *before* assembling the
    // transaction, so the confirmation list matches what will actually be
    // processed (mirrors scoop-update.ps1: test_running_process runs before
    // the upgrade list is confirmed/downloaded). Newly installed apps have
    // no apps/<name> directory yet, so `installable` never matches.
    let (upgradable, replaceable) = filter_not_running(session, upgradable, replaceable)?;

    if !only_upgrade && !installable.is_empty() {
        transaction.set_install(installable);
    }

    let upgradable = upgradable
        .into_iter()
        // Without Force only packages with an upgradable reference are
        // taken; with Force every strictly-installed package is reinstalled
        // at its current version, so the filter must not drop them.
        .filter(|p| force || p.upgradable_version().is_some())
        .collect::<Vec<_>>();

    let no_upgrade = options.contains(&SyncOption::NoUpgrade);
    if !no_upgrade && !upgradable.is_empty() {
        let (held, upgradable_list): (Vec<_>, Vec<_>) =
            upgradable.into_iter().partition(|p| p.is_held());

        // Emit PackageHeld for each held package
        for p in &held {
            if let Some(tx) = session.emitter() {
                let _ = tx.send(Event::PackageHeld {
                    name: p.name().to_string(),
                    version: p.version().to_string(),
                });
            }
        }

        if !upgradable_list.is_empty() {
            transaction.set_upgrade(upgradable_list);
        }
    }

    let no_replace = options.contains(&SyncOption::NoReplace);
    if !no_replace && !replaceable.is_empty() {
        transaction.set_replace(replaceable);
    }

    let reuse_cache = !options.contains(&SyncOption::NoCache);

    let packages = transaction.add_view();
    if packages.is_empty() {
        return Ok(());
    }

    let mut set = download::PackageSet::new(session, &packages, reuse_cache)?;

    let offline = options.contains(&SyncOption::Offline);
    let mut should_offline = true;

    if !offline {
        if let Some(tx) = session.emitter() {
            let _ = tx.send(Event::PackageDownloadSizingStart);
        }

        let download_size = set.calculate_download_size().await?;
        // Only a fully cache-hit set counts as offline. `estimated` means at
        // least one HEAD failed (size unknown) — treating that as offline
        // would silently turn a network failure into a bogus cache-miss
        // verify error instead of attempting (and failing) the download.
        should_offline = download_size.total == 0 && !download_size.estimated;
        transaction.set_download_size(download_size);

        if let Some(tx) = session.emitter() {
            let _ = tx.send(Event::PackageDownloadSizingDone);
        }
    }

    let gate = should_gate(session, options, std::io::stdin().is_terminal());
    if !confirm_transaction(session, &transaction, gate).await? {
        // User declined: not an error, but not a success either — callers
        // exit 0 without the "Everything is ok!" message.
        return Err(Error::UserAborted);
    }

    // The resolution/planning phase ends here: queries, dependency resolution,
    // download sizing and user confirmation are done. Emit PackageResolveDone
    // so the resolve phase is bounded before the download/commit phase (whose
    // own status events take over the status line). sync() still re-sends it on
    // error paths to keep the event loop from hanging.
    if let Some(tx) = session.emitter() {
        let _ = tx.send(Event::PackageResolveDone);
    }

    let skip_hash_check = options.contains(&SyncOption::SkipHashCheck);
    let download_only = options.contains(&SyncOption::DownloadOnly);

    // Pipelined mode (`install_during_download`): commit each package the
    // moment its own transfer and hash check are done, while the rest keep
    // downloading. A download-only run has nothing to commit, so it keeps the
    // batch pipeline.
    let pipeline = !download_only && session.config().install_during_download();

    let mut failed_names: Vec<String> = Vec::new();
    if pipeline {
        // Producer and consumer run as two concurrent futures in this task:
        // the installer awaits a commit (possibly for minutes) while the
        // download stream keeps being polled, so the other transfers never
        // stop.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        // `set` already has remote_size filled by calculate_download_size above
        // (used for the confirm prompt) — fragmented download and the progress
        // bar depend on it, so the same set must be handed to the downloader.
        let produce = download::download_and_verify_streamed(
            &mut set,
            skip_hash_check,
            should_offline,
            out_tx,
        );
        let consume = commit_install_streamed(session, &packages, &mut out_rx, &mut failed_names);
        tokio::try_join!(produce, consume)?;
    } else {
        // Idents of packages that failed to download / verify and must be
        // skipped. Always populated: a failed package never aborts the batch.
        let failed =
            download::download_and_verify(&mut set, skip_hash_check, should_offline).await?;

        // Failures are reported by package name; idents carry the `bucket/`
        // prefix.
        failed_names.extend(failed.iter().map(|ident| package_name_of(ident)));

        // Drop packages that failed to download or verify; the rest are
        // committed. This is what makes one broken download harmless to the
        // whole batch.
        let committed: Vec<&Package> = packages
            .iter()
            .copied()
            .filter(|p| !failed.contains(&p.ident()))
            .collect();

        if !download_only {
            failed_names.extend(commit_install(session, &committed).await);
        }
    }

    if failed_names.is_empty() {
        return Ok(());
    }
    failed_names.sort();
    failed_names.dedup();

    // `ignore_failures` decides the exit code only: the batch already installed
    // everything it could. Without it the failures fail the command, like
    // upstream's `exit [int]($failed_count -gt 0)` (`libexec/scoop-install.ps1:190-192`).
    if ignore_failures {
        return Ok(());
    }
    Err(Error::BatchFailed {
        failed: failed_names,
    })
}

/// Result of a running-process check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunningCheck {
    /// No process is running under `apps/<name>`; the operation may proceed.
    NotRunning,
    /// A process is running under `apps/<name>` and `ignore_running_processes`
    /// is off: this package is skipped (the warning was already printed) while
    /// the rest of the batch carries on.
    ///
    /// Scoop's default branch returns `$true`, which every caller turns into a
    /// skip (`lib/install.ps1:543-547`, `scoop-update.ps1:297-300`,
    /// `scoop-uninstall.ps1:65-67`, `scoop-reset.ps1:71-74`).
    Running,
    /// A process is running under `apps/<name>` but `ignore_running_processes`
    /// is on: the operation proceeds and rewrites an app that is still open
    /// (the warning was already printed).
    ///
    /// Scoop's ignore branch returns `$false` — "not running" — so the caller
    /// carries on (`lib/install.ps1:539-542`); that is the configuration's
    /// documented meaning, "proceed while the app is running".
    Ignored,
}

/// The sync verb that asks whether an app is running.
///
/// It selects the localized skip wording ("skip updating" / "skip
/// reinstalling", ...). A gerund cannot be derived from a bare verb in every
/// locale, so each verb owns its own message key instead of being interpolated
/// into one template.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunningAction {
    /// `hok update` / `hok upgrade` (the upgrade half of `install`).
    Update,
    /// `hok reinstall`.
    Reinstall,
    /// `hok uninstall`.
    Uninstall,
    /// `hok reset`.
    Reset,
}

impl RunningAction {
    /// The localized "Running process detected, skip <verb>ing '%{name}'."
    /// message for this verb.
    fn skip_message(self, name: &str) -> String {
        match self {
            Self::Update => hok_i18n::t!("cmd.running_process_update", name = name),
            Self::Reinstall => hok_i18n::t!("cmd.running_process_reinstall", name = name),
            Self::Uninstall => hok_i18n::t!("cmd.running_process_uninstall", name = name),
            Self::Reset => hok_i18n::t!("cmd.running_process_reset", name = name),
        }
    }
}

/// Drop packages whose app is currently running, *before* the transaction is
/// assembled, so the confirmation list matches what will actually be
/// processed. A running app is skipped unless `ignore_running_processes` says
/// to carry on — Scoop skips it by default and keeps updating the rest of the
/// batch (`scoop-update.ps1:296-300`).
fn filter_not_running(
    session: &Session,
    upgradable: Vec<Package>,
    replaceable: Vec<Package>,
) -> Fallible<(Vec<Package>, Vec<Package>)> {
    let filter = |packages: Vec<Package>| -> Fallible<Vec<Package>> {
        let mut kept = Vec::new();
        for pkg in packages {
            match check_not_running(session, pkg.name(), RunningAction::Update)? {
                // The check printed the reason: a `Running` app is dropped
                // from the batch, an `Ignored` one is carried through.
                RunningCheck::Running => {}
                RunningCheck::NotRunning | RunningCheck::Ignored => kept.push(pkg),
            }
        }
        Ok(kept)
    };
    Ok((filter(upgradable)?, filter(replaceable)?))
}

/// Check whether the given package's process is running under `apps/<name>`
/// (matches PS1's `test_running_process`).
///
/// A running process warns — never fails — and the message it prints is the
/// whole decision: without `ignore_running_processes` the app is skipped
/// ([`RunningCheck::Running`]), with it the operation carries on
/// ([`RunningCheck::Ignored`]). Those are exactly the two branches of
/// `lib/install.ps1:534-551`: the default one returns `$true` (skip), the
/// ignore one `$false` (proceed).
///
/// The individual processes are emitted as [`Output::Detail`][1] rather than
/// baked into the message, so a frontend shows them only where it is verbose
/// enough for them; libscoop stays agnostic to that choice.
///
/// [1]: crate::output::Output::Detail
pub fn check_not_running(
    session: &Session,
    name: &str,
    action: RunningAction,
) -> Fallible<RunningCheck> {
    let app_dir = session.app_dir(name);
    // Process enumeration failure must not be silently treated as "nothing
    // is running" — that could overwrite an app which is in use. Fail
    // closed instead (the caller aborts or skips the package).
    let mut running = internal::os::running_processes_under(&app_dir)?;

    // Exclude the current process: `hok update hok` runs from inside the
    // very app it is about to replace. Upstream Scoop never checks the
    // running scoop process (scoop-update.ps1 removes 'scoop' from the app
    // list before test_running_process); the running binary is replaced by
    // version-dir switching, so proceeding is safe.
    let self_pid = std::process::id();
    running.retain(|p| p.pid != self_pid);

    if running.is_empty() {
        return Ok(RunningCheck::NotRunning);
    }

    let ignored = session.config().ignore_running_processes();
    if ignored {
        // The ignore branch rewrites an app that is still open, so say what
        // that risks instead of announcing a skip that will not happen.
        session
            .output()
            .warn(hok_i18n::t!("cmd.running_process_ignored", name = name));
    } else {
        session.output().warn(action.skip_message(name));
    }

    // The process list trails the message it belongs to, as gated detail
    // rather than part of the message.
    for p in &running {
        session
            .output()
            .detail(format!("{} (pid {})", p.name, p.pid));
    }

    Ok(if ignored {
        RunningCheck::Ignored
    } else {
        RunningCheck::Running
    })
}

/// Commit package installation: extract files, run scripts, create symlinks,
/// shims, and shortcuts.
///
/// Returns the names of the packages that failed. A failed package never stops
/// the rest of the batch — upstream wraps each app in its own `try`/`catch` and
/// keeps going (`libexec/scoop-install.ps1:178-192`).
async fn commit_install(session: &Session, packages: &[&Package]) -> Vec<String> {
    let total = packages.len();
    let mut failed = Vec::new();
    for (i, &pkg) in packages.iter().enumerate() {
        commit_one_reported(session, pkg, i + 1, total, &mut failed).await;
    }
    failed
}

/// Commit one package, recording a failure instead of propagating it.
///
/// `index`/`total` only drive the frontend's "installing n/m" line, so a caller
/// with a different numbering (the pipelined installer keeps the plan's
/// positions) can pass its own.
async fn commit_one_reported(
    session: &Session,
    pkg: &Package,
    index: usize,
    total: usize,
    failed: &mut Vec<String>,
) {
    if let Err(e) = commit_one_install(session, pkg, index, total).await {
        if let Some(tx) = session.emitter() {
            let _ = tx.send(Event::PackageCommitFailed {
                name: pkg.name().to_owned(),
                index,
                total,
                error: e.to_string(),
            });
        }
        session.output().error(hok_i18n::t!(
            "cmd.failed_install",
            name = pkg.name(),
            error = e
        ));
        failed.push(pkg.name().to_owned());
    }
}

/// `bucket/name` → `name`, for the tail summary of a batch.
fn package_name_of(ident: &str) -> String {
    ident
        .split_once('/')
        .map(|(_, name)| name)
        .unwrap_or(ident)
        .to_owned()
}

/// Pipelined commit: install each package the moment it is installable — its
/// own transfer and hash check are done — while the rest keep downloading.
///
/// Runs concurrently with [`download::download_and_verify_streamed`] (same
/// task, via `tokio::try_join!`), so awaiting a commit never stops the transfer
/// stream.
///
/// Readiness alone is not enough to commit: the plan is in dependency-first
/// order (`resolve::resolve_dependencies`), and a package must not be installed
/// before a package it depends on. A fully-cached package would otherwise sit
/// behind the first (possibly huge) transfer of the batch — exactly the case
/// `install_during_download` exists to avoid — so the consumer commits any
/// ready package whose in-batch dependencies are already resolved, taking the
/// lowest plan position first. Order among independent packages is therefore
/// completion order, not plan order; `(k/N)` still counts plan positions.
async fn commit_install_streamed(
    session: &Session,
    packages: &[&Package],
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<download::PkgOutcome>,
    failed: &mut Vec<String>,
) -> Fallible<()> {
    let total = packages.len();
    let mut schedule = CommitSchedule::new(packages);

    while let Some(outcome) = rx.recv().await {
        // This package is about to be committed while the rest keep
        // transferring; a frontend that draws a row can fold it out of the
        // in-flight set here.
        if let Some(tx) = session.emitter() {
            let _ = tx.send(Event::PackageDownloadPackageDone {
                ident: outcome.ident.clone(),
            });
        }
        // Inline verification messages were deferred while the bar was live;
        // the frontend draws them above the row rather than on it.
        for msg in outcome.verify_errors {
            session.output().error(msg);
        }
        if let Some(ident) = &outcome.failed_ident {
            failed.push(package_name_of(ident));
        }
        for index in schedule.settle(outcome.index, outcome.failed_ident.is_none()) {
            commit_one_reported(session, packages[index], index + 1, total, failed).await;
        }
    }

    Ok(())
}

/// Which of the batch's packages may be committed now.
///
/// The plan is dependency-first, so a package's in-batch dependencies always
/// sit at lower positions. A settled package becomes committable once every
/// such dependency is resolved; the lowest committable position goes first,
/// which keeps independent packages in plan order while never letting an
/// unresolved dependency be overtaken.
struct CommitSchedule {
    /// Settled as installable (its transfer and hash check passed).
    ready: Vec<bool>,
    /// Committed, or failed and therefore never committed.
    resolved: Vec<bool>,
    /// In-batch dependencies that have not been resolved yet.
    blocking: Vec<usize>,
    /// The positions each position blocks.
    dependents: Vec<Vec<usize>>,
}

impl CommitSchedule {
    fn new(packages: &[&Package]) -> CommitSchedule {
        let total = packages.len();
        let mut positions: std::collections::HashMap<&str, Vec<usize>> =
            std::collections::HashMap::new();
        for (index, pkg) in packages.iter().enumerate() {
            positions.entry(pkg.name()).or_default().push(index);
        }

        let mut dependents = vec![Vec::new(); total];
        let mut blocking = vec![0usize; total];
        for (index, pkg) in packages.iter().enumerate() {
            // The dependency list that matters is the version about to be
            // installed: for an upgrade the package holds the installed
            // manifest, while `upgradable()` is the new one. A dependency may
            // be written as `bucket/name`, so match on the name part.
            for name in pkg.upgradable().unwrap_or(pkg).dependencies() {
                let name = name.rsplit('/').next().unwrap_or(name.as_str());
                for &dep in positions.get(name).into_iter().flatten() {
                    // Dependency-first order guarantees `dep < index`. A
                    // position the plan put later cannot be honoured by a
                    // position-based schedule, so it is ignored — the plan
                    // stays the authority on order.
                    if dep >= index {
                        continue;
                    }
                    dependents[dep].push(index);
                    blocking[index] += 1;
                }
            }
        }

        CommitSchedule {
            ready: vec![false; total],
            resolved: vec![false; total],
            blocking,
            dependents,
        }
    }

    /// Record the outcome for `index`; returns the positions to commit now, in
    /// ascending order.
    ///
    /// A failed transfer is resolved immediately and never committed, but it
    /// must not leave its dependents waiting: the batch path also drops the
    /// failed package and commits everything else.
    fn settle(&mut self, index: usize, installable: bool) -> Vec<usize> {
        if installable {
            self.ready[index] = true;
        } else {
            self.resolve(index);
        }
        let mut out = Vec::new();
        self.drain(&mut out);
        out
    }

    /// Mark `index` as finally handled and release the positions it blocks.
    fn resolve(&mut self, index: usize) {
        if std::mem::replace(&mut self.resolved[index], true) {
            return;
        }
        for &dependent in &self.dependents[index] {
            self.blocking[dependent] = self.blocking[dependent].saturating_sub(1);
        }
    }

    /// Collect every currently committable position, lowest first, resolving
    /// each one as it is collected so its dependents join the same pass.
    fn drain(&mut self, out: &mut Vec<usize>) {
        loop {
            let next = (0..self.ready.len())
                .find(|&i| self.ready[i] && !self.resolved[i] && self.blocking[i] == 0);
            let Some(index) = next else {
                return;
            };
            out.push(index);
            self.resolve(index);
        }
    }
}

async fn commit_one_install(
    session: &Session,
    pkg: &Package,
    index: usize,
    total: usize,
) -> Fallible<()> {
    // Extract config-derived values before the awaits so the config read guard
    // is dropped (a guard held across an await would block `config_mut()`).
    let no_junction = {
        let config = session.config();
        config.no_junction()
    };
    let apps_dir = session.apps_dir();

    // The install layout version: upstream rewrites `nightly` to
    // `nightly-YYYYMMDD` (lib/install.ps1:21-25), giving each daily build
    // its own versioned directory.
    let version = pkg.effective_version();

    let working_dir = session.versioned_dir(pkg.name(), &version);
    internal::fs::ensure_dir(&working_dir)?;

    debug!("commit: {} v{} - starting", pkg.name(), pkg.version());

    if let Some(tx) = session.emitter() {
        let old_ver = pkg.installed_version().unwrap_or_default().to_owned();
        let new_ver = pkg.version().to_owned();
        let _ = tx.send(Event::PackageCommitStart {
            name: pkg.name().to_owned(),
            index,
            total,
            old_version: old_ver,
            new_version: new_ver,
        });
    }

    // 1. extract/copy downloaded files
    let archives = operations::extract_archives(session, pkg, &working_dir).await?;
    operations::copy_downloaded_files(session, pkg, &working_dir, &archives)?;

    // 2. pre_install (Scoop order: after extract/copy, before link_current)
    if pkg.manifest().pre_install().is_some() {
        emit_step(
            session,
            pkg.name(),
            crate::PackageStepKind::RunHookScript,
            Some("pre_install".to_owned()),
        );
        debug!("commit: {} v{} - pre_install", pkg.name(), pkg.version());
        operations::run_script(
            session,
            pkg,
            &working_dir,
            None,
            "pre_install",
            "install",
            pkg.manifest().pre_install(),
        )
        .await?;
    }

    // 3. installer, $dir = version dir)
    if let Some(installer) = pkg.manifest().installer() {
        match installer.file() {
            Some(file) => {
                let mut object = file.to_owned();
                if let Some(args) = installer.args()
                    && !args.is_empty()
                {
                    object.push(' ');
                    object.push_str(&args.join(" "));
                }
                emit_step(
                    session,
                    pkg.name(),
                    crate::PackageStepKind::RunInstallerFile,
                    Some(object),
                );
            }
            None => {
                // Script-only installer: surfaced as a hook-script line.
                emit_step(
                    session,
                    pkg.name(),
                    crate::PackageStepKind::RunHookScript,
                    Some("installer".to_owned()),
                );
            }
        }
        operations::run_hook(
            session,
            pkg,
            &working_dir,
            "installer",
            "install",
            installer.file(),
            installer.args(),
            installer.keep(),
            installer.script(),
        )
        .await?;
    }

    // 3.25 Undo installers that added the app directory to PATH
    // (Scoop order: `ensure_install_dir_not_in_path` right after the
    // installer, before `link_current`).
    env::ensure_install_dir_not_in_path(session, &working_dir)?;

    // 3.5 Upgrade: clean up the old version's env before relinking
    // (mirrors scoop-update.ps1, which runs env_rm_path/env_rm against
    // $old_manifest before the new version is installed).
    if let Some(old_version) = pkg.installed_version() {
        debug!(
            "commit: {} v{} - env remove (old {})",
            pkg.name(),
            pkg.version(),
            old_version
        );
        let version = session.current_dir_name(old_version);
        // Locate the old manifest in the *real* version directory: `current`
        // still points at the old version here (link_current runs later), but
        // it is only a junction to this dir — going through it would mean
        // re-resolving a version we already know, and would land on a
        // different dir if the junction is stale. Fall back to the new
        // manifest if the old one can't be read. The old dir carries whichever
        // metadata name its installer wrote (`scoop-manifest.json` for hok and
        // Scoop >= 0.6.0, `manifest.json` before that).
        let old_dir = session.versioned_dir(pkg.name(), old_version);
        let old_manifest = install_state::installed_manifest_path(&old_dir)
            .and_then(|path| crate::package::manifest::parse_file(path).ok());
        match old_manifest {
            Some(m) => env::remove_with_manifest(session, pkg, &m, version)?,
            None => env::remove(session, pkg)?,
        }
    }

    // 4. link_current (Scoop order: after installer, before shims)
    debug!("commit: {} v{} - link_current", pkg.name(), pkg.version());
    operations::link_current(&apps_dir.join(pkg.name()), &working_dir, no_junction)?;
    emit_step(
        session,
        pkg.name(),
        crate::PackageStepKind::LinkCurrent,
        None,
    );

    // 5. shims + shortcuts
    debug!(
        "commit: {} v{} - shims/shortcuts",
        pkg.name(),
        pkg.version()
    );
    for shim_name in shim_display_names(pkg) {
        emit_step(
            session,
            pkg.name(),
            crate::PackageStepKind::CreateShim,
            Some(shim_name),
        );
    }
    shim::add(session, pkg)?;
    for shortcut_name in shortcut_display_names(pkg) {
        emit_step(
            session,
            pkg.name(),
            crate::PackageStepKind::CreateShortcut,
            Some(shortcut_name),
        );
    }
    shortcut::add(session, pkg)?;

    // 5.25 psmodule (Scoop order: after shims/shortcuts, before env)
    debug!("commit: {} v{} - psmodule", pkg.name(), pkg.version());
    if let Some(module) = psmodule_display_name(pkg) {
        emit_step(
            session,
            pkg.name(),
            crate::PackageStepKind::AddPsModule,
            Some(module),
        );
    }
    psmodule::add(session, pkg)?;

    // 5.5 env (Scoop order: after shims/shortcuts, before persist)
    debug!("commit: {} v{} - env", pkg.name(), pkg.version());
    if let Some(paths) = pkg.manifest().env_add_path()
        && !paths.is_empty()
    {
        emit_step(
            session,
            pkg.name(),
            crate::PackageStepKind::AddEnvPath,
            joined_or_none(paths.iter().map(|s| s.to_string()).collect()),
        );
    }
    if let Some(vars) = pkg.manifest().env_set() {
        let mut keys = vars.keys().cloned().collect::<Vec<_>>();
        keys.sort();
        for key in keys {
            emit_step(
                session,
                pkg.name(),
                crate::PackageStepKind::SetEnvVar,
                Some(key),
            );
        }
    }
    env::add(session, pkg)?;

    // 6. persist (Scoop order: after shims, before post_install)
    debug!("commit: {} v{} - persist", pkg.name(), pkg.version());
    if let Some(persist) = pkg.manifest().persist() {
        for item in persist {
            let source = item
                .first()
                .copied()
                .unwrap_or_default()
                .trim_end_matches(['/', '\\']);
            emit_step(
                session,
                pkg.name(),
                crate::PackageStepKind::PersistLink,
                Some(source.to_owned()),
            );
        }
    }
    persist::link(session, pkg)?;
    // 6.1 persist_permission (upstream install.ps1:67): global installs
    // with persist data grant the Users group write access on the global
    // persist root, so non-admin users can write persisted data.
    persist::persist_permission(session, pkg)?;

    // Runtime entry dir: the `current` junction, or the version dir under
    // `NO_JUNCTION` — upstream's `$dir` after `link_current`
    // (lib/install.ps1:58). `$original_dir` stays the real version dir
    // (`working_dir`); the two are only equal before the link.
    let runtime_dir = session
        .app_dir(pkg.name())
        .join(session.current_dir_name(&version));

    // 7. post_install (Scoop order: last hook). Runs with `$dir` = the
    // `current` junction (upstream `link_current` reassigns $dir), while
    // `$original_dir` stays the real version dir.
    if pkg.manifest().post_install().is_some() {
        emit_step(
            session,
            pkg.name(),
            crate::PackageStepKind::RunHookScript,
            Some("post_install".to_owned()),
        );
        debug!("commit: {} v{} - post_install", pkg.name(), pkg.version());
        operations::run_script(
            session,
            pkg,
            &runtime_dir,
            Some(&working_dir),
            "post_install",
            "install",
            pkg.manifest().post_install(),
        )
        .await?;
    }

    if let Some(tx) = session.emitter() {
        let _ = tx.send(Event::PackageCommitDone {
            name: pkg.name().to_owned(),
            index,
            total,
        });
    }

    // Emit post-install notes if the manifest has them.
    // Mirror Scoop's `show_notes` (install.ps1:355-361): substitute the Scoop
    // path placeholders with real paths. It receives the post-`link_current`
    // `$dir` (the `current` junction) and the pre-link `$original_dir` (the
    // real version dir) as **separate** values, so a note's `$dir` must not
    // silently resolve to the version directory.
    if let Some(notes) = pkg.manifest().notes() {
        let notes_text = notes
            .iter()
            .map(|n| {
                operations::expand_scoop_str_with_dirs(
                    n,
                    session,
                    pkg,
                    &runtime_dir,
                    &working_dir,
                    "install",
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(tx) = session.emitter() {
            let _ = tx.send(Event::PackageNotes(notes_text));
        }
    }

    debug!(
        "commit: {} v{} - writing metadata",
        pkg.name(),
        pkg.version()
    );

    // 7. Write install metadata
    // The metadata dir mirrors the `$dir` upstream uses after `link_current`
    // (lib/install.ps1): the junction path with junctions, the version dir
    // under `NO_JUNCTION`.
    let meta_dir = runtime_dir.clone();

    // 1. Copy manifest from bucket to <meta_dir>/scoop-manifest.json
    // (upstream `save_installed_manifest`, lib/manifest.ps1:123-132)
    let manifest_dst = meta_dir.join(install_state::SCOOP_MANIFEST_JSON);
    if pkg.bucket() == ISOLATED_PACKAGE_BUCKET {
        // Isolated installs (URL / local path / generated version): persist
        // the raw manifest text captured at resolve time; fall back to
        // copying the source file.
        match pkg.manifest().raw() {
            Some(raw) => match std::fs::write(&manifest_dst, raw) {
                Ok(_) => {}
                Err(e) => {
                    return Err(Error::Custom(format!(
                        "could not write manifest to {:?}: {}",
                        manifest_dst, e
                    )));
                }
            },
            None => match std::fs::copy(pkg.manifest().path(), &manifest_dst) {
                Ok(_) => {}
                Err(e) => {
                    return Err(Error::Custom(format!(
                        "could not copy manifest from {:?}: {}",
                        pkg.manifest().path(),
                        e
                    )));
                }
            },
        }
    } else {
        // Use bucket path (manifest.path() may be virtual when loaded from cache)
        let bucket_path = session.bucket_dir(pkg.bucket());
        let manifest_src = {
            let primary = bucket_path
                .join("bucket")
                .join(format!("{}.json", pkg.name()));
            let fallback = bucket_path.join(format!("{}.json", pkg.name()));
            if primary.exists() { primary } else { fallback }
        };
        match std::fs::copy(&manifest_src, manifest_dst) {
            Ok(_) => {}
            Err(e) => {
                return Err(Error::Custom(format!(
                    "could not copy manifest from {:?}: {}",
                    manifest_src, e
                )));
            }
        }
    }

    // 2. Write <meta_dir>/scoop-install.json
    // (upstream `save_install_info` stores architecture, url, bucket —
    //  lib/install.ps1:73; the architecture is the *selected* one, i.e.
    //  after the `default_architecture` config and `-a/--arch` overrides, and
    //  after `Get-SupportedArchitecture`'s ARM64 fallback, lib/install.ps1:27)
    //
    // Same `Get-SupportedArchitecture` fallback the manifest field selection
    // applies ([`Manifest::effective_arch`]): on an ARM64 host whose manifest
    // has no `arm64` variant, upstream records `64bit`/`32bit`, not `arm64`.
    let arch = pkg.manifest().effective_arch().name();
    // `url`/`bucket` mirror upstream `save_install_info` (lib/install.ps1:73):
    // isolated installs record the manifest *source* as `url` (no bucket);
    // bucket installs record the bucket (no `url`). Null-valued fields are
    // omitted on serialization (InstallInfo `skip_serializing_if`), exactly
    // like Scoop's null-key stripping — writing the download URL here would
    // otherwise make original Scoop's `manifest()` try to `ConvertFrom-Json`
    // the artifact (lib/manifest.ps1: `if ($url) { url_manifest $url }`).
    let install_info = InstallInfo::new(
        arch.to_owned(),
        if pkg.bucket() == ISOLATED_PACKAGE_BUCKET {
            None
        } else {
            Some(pkg.bucket().to_owned())
        },
        if pkg.bucket() == ISOLATED_PACKAGE_BUCKET {
            Some(pkg.manifest().path().display().to_string())
        } else {
            None
        },
    );
    if let Err(e) = internal::fs::write_json(
        meta_dir.join(install_state::SCOOP_INSTALL_JSON),
        &install_info,
    ) {
        return Err(Error::Custom(format!("scoop-install.json write: {}", e)));
    }

    // The package that provides the shim template refreshes the existing shims
    // as soon as it is installed (upstream `lib/install.ps1`: `if ($app -eq
    // (get_config SHIM)) { Update-ShimInstance }`).
    if session
        .config()
        .shim()
        .is_some_and(|shim| shim.eq_ignore_ascii_case(pkg.name()))
    {
        shim::refresh_all_shims(session)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test that installer.file execution path works correctly.
    #[tokio::test]
    async fn test_installer_file_execution() {
        let tmp = crate::test_utils::tmpdir("installer_file");

        // Test 1: capture exit code via cmd.exe /c
        let exit_code = crate::internal::os::run_gui(
            &std::path::PathBuf::from("cmd.exe"),
            &["/c", "exit /b 42"],
            Some(&tmp),
        )
        .unwrap();
        assert_eq!(exit_code, 42, "should capture exit code from cmd.exe /c");

        // Test 2: create a file via PowerShell (used in many Scoop installer scripts)
        let marker = tmp.join("ran.txt");
        let status = crate::internal::os::ps_command()
            .arg("-Command")
            .arg(format!(
                "New-Item -Path '{}' -ItemType File -Force | Out-Null",
                marker.display()
            ))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(0), "powershell script should exit 0");
        assert!(
            marker.exists(),
            "powershell should have created marker file"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A verbose lifecycle step marker is delivered over the event bus.
    #[tokio::test]
    async fn test_emit_step_delivers_package_step() {
        let root = crate::test_utils::tmpdir("emit_step");
        let session = crate::test_utils::test_session(&root);
        let mut rx = session.event_bus().receiver().expect("event bus receiver");

        emit_step(
            &session,
            "app",
            crate::PackageStepKind::CreateShim,
            Some("7z".to_owned()),
        );

        let event = rx.try_recv().expect("PackageStep should be delivered");
        assert!(
            matches!(
                event,
                Event::PackageStep {
                    name,
                    kind: crate::PackageStepKind::CreateShim,
                    object: Some(object),
                } if name == "app" && object == "7z"
            ),
            "expected a CreateShim PackageStep for '7z'"
        );
    }

    /// Shim display names mirror `Shim::new`: bare `[target]` yields the target
    /// basename, `[target, name, args...]` yields the explicit name.
    #[test]
    fn test_shim_display_names() {
        use crate::package::manifest::{Manifest, parse_file};
        let root = crate::test_utils::tmpdir("shim_display");
        let json = r#"{
            "version": "1.0.0",
            "homepage": "https://example.com",
            "license": "MIT",
            "bin": [["bin/tool.exe"], ["bin/gui.exe", "tool-gui"], ["tool.bat", "tb", "-x"]]
        }"#;
        let p = root.join("manifest.json");
        std::fs::write(&p, json).unwrap();
        let manifest: Manifest = parse_file(&p).unwrap();
        // Wrap a Package so shim_display_names can read `.bin()`.
        let pkg = crate::package::Package::from("tool", "main", manifest);
        let names = shim_display_names(&pkg);
        assert_eq!(names, vec!["tool", "tool-gui", "tb"]);
    }

    /// Shortcut and ps-module display helpers read `manifest.shortcuts[][1]`
    /// and `manifest.psmodule.name`, mirroring the add/remove operations.
    #[test]
    fn test_shortcut_and_psmodule_display_helpers() {
        use crate::package::manifest::{Manifest, parse_file};
        let root = crate::test_utils::tmpdir("shortcut_display");
        let json = r#"{
            "version": "1.0.0",
            "homepage": "https://example.com",
            "license": "MIT",
            "shortcuts": [["bin/tool.exe", "My Tool", "-a"], ["bin/other.exe", "Other"]],
            "psmodule": { "name": "MyToolPS" }
        }"#;
        let p = root.join("manifest.json");
        std::fs::write(&p, json).unwrap();
        let manifest: Manifest = parse_file(&p).unwrap();
        let pkg = crate::package::Package::from("tool", "main", manifest);

        assert_eq!(shortcut_display_names(&pkg), vec!["My Tool", "Other"]);
        assert_eq!(psmodule_display_name(&pkg).as_deref(), Some("MyToolPS"));
    }
    #[tokio::test]
    async fn test_url_fragment_rename() {
        let tmp = crate::test_utils::tmpdir("fragment_rename");

        // Simulate cache file with hash-based name
        let cache_file = tmp.join("pkg#1.0#abc1234.exe");
        std::fs::write(&cache_file, b"dummy").unwrap();
        let work_dir = tmp.join("work");
        std::fs::create_dir_all(&work_dir).unwrap();

        // Simulate the copy logic: url#/installer.exe → target = "installer.exe"
        let url = "https://example.com/setup.exe#/installer.exe";
        let cache_name = "pkg#1.0#abc1234.exe";
        let target_name = url.split('#').nth(1).unwrap().trim_start_matches('/');
        assert_eq!(target_name, "installer.exe");

        let dst = work_dir.join(target_name);
        std::fs::copy(&cache_file, &dst).unwrap();
        assert!(dst.exists(), "should copy directly as installer.exe");
        assert!(!work_dir.join(cache_name).exists(), "no hash-named copy");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Test URL without fragment: use original filename from URL path
    #[tokio::test]
    async fn test_url_filename_without_fragment() {
        let url = "https://example.com/dopus_patcher.exe";
        let filename = std::path::Path::new(url)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap();
        assert_eq!(filename, "dopus_patcher.exe");
    }

    // ── only_upgrade existence check ─────────────────────────────────────────

    const TEST_MANIFEST: &str =
        r#"{"version": "1.0.0", "homepage": "https://example.com", "license": "MIT"}"#;

    /// A named package that is not installed must not abort the batch:
    /// Scoop's `Confirm-InstallationStatus` reports it and drops it, and the
    /// command still exits 0 (`scoop-update.ps1:424-427,468`).
    #[tokio::test]
    async fn only_upgrade_missing_package_is_reported_not_fatal() {
        let root = crate::test_utils::tmpdir("only_upgrade_missing");
        let session = crate::test_utils::test_session(&root);

        install(&session, &["ghost"], &[SyncOption::OnlyUpgrade])
            .await
            .expect("a missing package must not fail the batch");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An installed package without a newer version must NOT be reported as
    /// missing — the Upgradable filter below silently skips it.
    #[tokio::test]
    async fn only_upgrade_installed_without_upgrade_is_ok() {
        let root = crate::test_utils::tmpdir("only_upgrade_no_new");
        let session = crate::test_utils::test_session(&root);

        crate::test_utils::mark_installed(&root, "curl", "main", TEST_MANIFEST, false);

        // No bucket manifest → nothing upgradable → Ok, no error raised.
        install(&session, &["curl"], &[SyncOption::OnlyUpgrade])
            .await
            .unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    /// With Force, an installed package with no newer version is still
    /// reinstalled at its current version — the transaction must not be
    /// empty (a regression: the upgradable_version filter used to drop all
    /// Force packages, making `update --force` a silent no-op).
    #[tokio::test]
    async fn only_upgrade_force_reinstalls_current_version() {
        let root = crate::test_utils::tmpdir("only_upgrade_force");
        let session = crate::test_utils::test_session(&root);

        crate::test_utils::write_bucket_manifest(&root, "main", "curl", NO_DOWNLOAD_MANIFEST);
        crate::test_utils::mark_installed(&root, "curl", "main", TEST_MANIFEST, false);

        install(
            &session,
            &["curl"],
            &[SyncOption::OnlyUpgrade, SyncOption::Force],
        )
        .await
        .unwrap();

        // The reinstall committed: a version dir was created under apps/curl.
        assert!(
            root.join("apps").join("curl").join("1.0.0").is_dir(),
            "force reinstall must commit, not no-op"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A missing package in a mixed batch is skipped (reported to stderr)
    /// while the installed one is still processed; `IgnoreFailures` no longer
    /// changes that, it only keeps a *commit* failure from aborting.
    #[tokio::test]
    async fn only_upgrade_ignore_failures_skips_missing() {
        let root = crate::test_utils::tmpdir("only_upgrade_ignore");
        let session = crate::test_utils::test_session(&root);

        crate::test_utils::mark_installed(&root, "curl", "main", TEST_MANIFEST, false);

        // "ghost" is missing but IgnoreFailures lets the rest proceed.
        install(
            &session,
            &["ghost", "curl"],
            &[SyncOption::OnlyUpgrade, SyncOption::IgnoreFailures],
        )
        .await
        .unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A broken/partial install (app dir exists, no usable `current`) cannot
    /// be updated — mirror Scoop (`scoop-update.ps1` skips it with "Please
    /// reinstall it or fix the manifest.") so it must not hard-error as
    /// "not found", and the broken dir must be left untouched.
    #[tokio::test]
    async fn only_upgrade_broken_install_warns_and_skips() {
        let root = crate::test_utils::tmpdir("only_upgrade_broken");
        let session = crate::test_utils::test_session(&root);
        let pkg_dir = root.join("apps").join("doubao");
        // Version dir with metadata but no `current` junction: broken.
        std::fs::create_dir_all(pkg_dir.join("1.0.0")).unwrap();
        std::fs::write(pkg_dir.join("1.0.0").join("manifest.json"), TEST_MANIFEST).unwrap();
        std::fs::write(
            pkg_dir.join("1.0.0").join("install.json"),
            r#"{"architecture": "64bit", "bucket": "main"}"#,
        )
        .unwrap();

        // Must not hard-error: a broken install is skipped with a warning,
        // not treated as "package not found".
        install(&session, &["doubao"], &[SyncOption::OnlyUpgrade])
            .await
            .unwrap();

        // update must not modify the broken app dir.
        assert!(
            pkg_dir.exists(),
            "update must not remove the broken app dir"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── isolated installs (URL / local path / @version) ────────────────────

    const NO_DOWNLOAD_MANIFEST: &str = r#"{
        "version": "1.0.0",
        "homepage": "https://example.com",
        "license": "MIT"
    }"#;

    /// A local-path manifest installs as an isolated package:
    /// `scoop-manifest.json` persists the raw source text and
    /// `scoop-install.json` records the source path with no bucket (the names
    /// Scoop >= 0.6.0 writes).
    #[tokio::test]
    async fn install_local_path_manifest_is_isolated() {
        let root = crate::test_utils::tmpdir("install_local_path");
        let session = crate::test_utils::test_session(&root);

        let manifest_path = root.join("myapp.json");
        std::fs::write(&manifest_path, NO_DOWNLOAD_MANIFEST).unwrap();

        install(&session, &[manifest_path.to_str().unwrap()], &[])
            .await
            .unwrap();

        let app_dir = root.join("apps").join("myapp");
        let meta_dir = app_dir.join("current");
        assert!(meta_dir.is_dir(), "app should be installed under current");

        let saved = std::fs::read_to_string(meta_dir.join("scoop-manifest.json")).unwrap();
        assert_eq!(saved, NO_DOWNLOAD_MANIFEST, "raw manifest text persisted");
        assert!(
            !meta_dir.join("manifest.json").exists(),
            "only the new manifest name is written"
        );

        let install_info: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(meta_dir.join("scoop-install.json")).unwrap(),
        )
        .unwrap();
        assert!(
            install_info["bucket"].is_null(),
            "isolated installs carry no bucket: {}",
            install_info
        );
        let url = install_info["url"].as_str().unwrap();
        assert!(
            url.ends_with("myapp.json"),
            "the install record url records the manifest source: {}",
            url
        );
        assert!(!url.contains("apps"), "url is the source, not an app path");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Installing the configured template package refreshes the existing shims
    /// (upstream `lib/install.ps1`: `if ($app -eq (get_config SHIM))`).
    #[tokio::test]
    async fn installing_the_template_package_refreshes_shims() {
        let root = crate::test_utils::tmpdir("install_shim_refresh");
        let session = crate::test_utils::test_session(&root);
        crate::config::set(&session, "shim", "myapp").unwrap();

        let shims = session.shims_dir();
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::write(
            shims.join("demo.shim"),
            "path = \"C:\\\\x\\\\demo.exe\"\r\n",
        )
        .unwrap();
        std::fs::write(shims.join("demo.exe"), b"stale").unwrap();

        let manifest_path = root.join("myapp.json");
        std::fs::write(&manifest_path, NO_DOWNLOAD_MANIFEST).unwrap();
        install(&session, &[manifest_path.to_str().unwrap()], &[])
            .await
            .unwrap();

        assert_ne!(
            std::fs::read(shims.join("demo.exe")).unwrap(),
            b"stale",
            "the template package must refresh existing stubs on install"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An `app@version` query where the version matches the resolved
    /// manifest installs that manifest as an isolated package.
    #[tokio::test]
    async fn install_version_matching_manifest_is_isolated() {
        let root = crate::test_utils::tmpdir("install_version_match");
        let session = crate::test_utils::test_session(&root);

        let manifest_path = root.join("myapp.json");
        std::fs::write(&manifest_path, NO_DOWNLOAD_MANIFEST).unwrap();

        install(
            &session,
            &[&format!("{}@1.0.0", manifest_path.display())],
            &[],
        )
        .await
        .unwrap();

        let meta_dir = root.join("apps").join("myapp").join("current");
        let saved = std::fs::read_to_string(meta_dir.join("scoop-manifest.json")).unwrap();
        assert_eq!(saved, NO_DOWNLOAD_MANIFEST);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A `name@version` query without autoupdate capability fails with the
    /// upstream error instead of installing the wrong version.
    #[tokio::test]
    async fn install_version_without_autoupdate_errors() {
        let root = crate::test_utils::tmpdir("install_version_no_au");
        let session = crate::test_utils::test_session(&root);

        let manifest_path = root.join("myapp.json");
        std::fs::write(&manifest_path, NO_DOWNLOAD_MANIFEST).unwrap();

        let err = install(
            &session,
            &[&format!("{}@2.0.0", manifest_path.display())],
            &[],
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not have autoupdate capability"),
            "{}",
            err
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── case-insensitive package queries ──────────────────────────────────

    /// `hok install Obsidian` must resolve the lowercase `obsidian` manifest,
    /// mirroring Scoop's case-insensitive package lookup (Windows FS).
    #[tokio::test]
    async fn install_query_is_case_insensitive() {
        let root = crate::test_utils::tmpdir("install_case_insensitive");
        let session = crate::test_utils::test_session(&root);
        crate::test_utils::write_bucket_manifest(&root, "main", "obsidian", NO_DOWNLOAD_MANIFEST);

        install(&session, &["Obsidian"], &[]).await.unwrap();

        let app_dir = root.join("apps").join("obsidian");
        assert!(app_dir.join("current").is_dir(), "app should be installed");
        assert!(
            app_dir.join("current").join("scoop-manifest.json").exists(),
            "manifest persisted"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bucket prefix matching is case-insensitive too: `Main/Obsidian` finds
    /// the `main` bucket's `obsidian` manifest.
    #[tokio::test]
    async fn install_query_bucket_prefix_is_case_insensitive() {
        let root = crate::test_utils::tmpdir("install_bucket_case");
        let session = crate::test_utils::test_session(&root);
        crate::test_utils::write_bucket_manifest(&root, "main", "obsidian", NO_DOWNLOAD_MANIFEST);

        install(&session, &["Main/Obsidian"], &[]).await.unwrap();

        let app_dir = root.join("apps").join("obsidian");
        assert!(app_dir.join("current").is_dir(), "app should be installed");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A bucket install records no `url` key in the install record — upstream
    /// `save_install_info` (lib/install.ps1:73) strips null-valued keys, so
    /// the byte output matches Scoop (`{"architecture","bucket"}`), and
    /// Scoop's `manifest()` won't try to `ConvertFrom-Json` an artifact URL.
    #[tokio::test]
    async fn install_from_bucket_writes_null_url() {
        let root = crate::test_utils::tmpdir("install_bucket_null_url");
        let session = crate::test_utils::test_session(&root);
        crate::test_utils::write_bucket_manifest(&root, "main", "obsidian", NO_DOWNLOAD_MANIFEST);

        install(&session, &["obsidian"], &[]).await.unwrap();

        let install_info: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("apps/obsidian/current/scoop-install.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(
            install_info.get("url").is_none(),
            "bucket installs must not record a url key (Scoop strips nulls): {}",
            install_info
        );
        assert_eq!(install_info["bucket"], "main", "bucket is recorded");

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── per-package counting closure (phase 3a) ─────────────────────────

    /// A successful install emits a `PackageCommitStart`/`PackageCommitDone`
    /// pair carrying the package's 1-based index and the commit total, so the
    /// CLI can render a `(k/N)` per-package closure.
    #[tokio::test]
    async fn commit_emits_indexed_start_done() {
        let root = crate::test_utils::tmpdir("commit_index_done");
        let session = crate::test_utils::test_session(&root);

        // Attach the frontend side of the event bus and pre-accept the
        // confirmation so `install` does not block waiting for a response.
        let bus = session.event_bus();
        let frontend_tx = bus.sender();
        let mut frontend_rx = bus.receiver().expect("fresh event bus receiver");
        frontend_tx
            .send(Event::PromptTransactionNeedConfirmResult(true))
            .await
            .unwrap();

        crate::test_utils::write_bucket_manifest(&root, "main", "obsidian", NO_DOWNLOAD_MANIFEST);

        // Use the `sync` shell (not bare `install`) so it emits the
        // `PackageSyncDone` sentinel the drain loop below waits on.
        super::super::sync(&session, vec!["obsidian"], vec![SyncOption::AssumeYes])
            .await
            .unwrap();

        // Collect the per-package closure events with their counters. The
        // outbound channel is held open by the session, so drain until the
        // `PackageSyncDone` sentinel the sync shell always emits last.
        let mut starts = vec![];
        let mut dones = vec![];
        while let Some(event) = frontend_rx.recv().await {
            match event {
                Event::PackageCommitStart {
                    name, index, total, ..
                } => {
                    starts.push((name, index, total));
                }
                Event::PackageCommitDone { name, index, total } => {
                    dones.push((name, index, total));
                }
                Event::PackageSyncDone => break,
                _ => {}
            }
        }
        assert_eq!(starts, vec![("obsidian".to_owned(), 1, 1)]);
        assert_eq!(dones, vec![("obsidian".to_owned(), 1, 1)]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A running app is a *skip* by default and a *carry-on* once
    /// `ignore_running_processes` is enabled, matching Scoop's
    /// `test_running_process` (`lib/install.ps1:534-551`: the default branch
    /// returns `$true` → the callers skip, the ignore branch `$false` → they
    /// carry on). Both outcomes warn; neither fails.
    ///
    /// The running processes are reported as `Detail`, not baked into the
    /// message, so only a frontend that is verbose enough shows them.
    #[test]
    fn check_not_running_skips_by_default_and_continues_when_ignored() {
        use std::sync::{Arc, Mutex};

        let root = crate::test_utils::tmpdir("check_not_running");
        let session = crate::test_utils::test_session(&root);

        // A long-running program living under `apps/<name>`, so the process
        // image path is inside the app directory (the same criterion as
        // Scoop's `$_.Path -like "$appdir\*"`).
        let app_dir = session.app_dir("app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let exe = app_dir.join("app.exe");
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
        std::fs::copy(
            std::path::Path::new(&system_root)
                .join("System32")
                .join("cmd.exe"),
            &exe,
        )
        .unwrap();

        let mut child = std::process::Command::new(&exe)
            .args(["/c", "ping -n 30 127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        // Wait until the child is visible to the process scan: it may take a
        // moment to start, and a false negative would make the assertions
        // below flaky.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::internal::os::running_processes_under(&app_dir)
            .unwrap()
            .is_empty()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the child process never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // One ordered transcript of every message, so the assertions below pin
        // both the wording and the order (the process list must *trail* its
        // message, never precede it).
        let events = Arc::new(Mutex::new(Vec::<(&'static str, String)>::new()));
        {
            let events = Arc::clone(&events);
            session
                .set_output(Arc::new(move |out: crate::output::Output| match out {
                    crate::output::Output::Warn(m) => events.lock().unwrap().push(("warn", m)),
                    crate::output::Output::Error(m) => events.lock().unwrap().push(("error", m)),
                    crate::output::Output::Detail(m) => events.lock().unwrap().push(("detail", m)),
                    _ => {}
                }))
                .unwrap();
        }

        // Default config: the app is skipped with the action's skip wording,
        // and the single live process follows it as one `name (pid N)` detail
        // (the name and the pid are live, so only the shape is asserted).
        assert_eq!(
            check_not_running(&session, "app", RunningAction::Update).unwrap(),
            RunningCheck::Running
        );
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 2, "one warning plus one detail");
            assert_eq!(events[0].0, "warn", "a skip is not an error");
            assert_eq!(
                events[0].1,
                hok_i18n::t!("cmd.running_process_update", name = "app")
            );
            assert_eq!(events[1].0, "detail");
            assert!(
                events[1].1.starts_with("app (pid ") && events[1].1.ends_with(')'),
                "unexpected detail line: {}",
                events[1].1
            );
        }

        // `ignore_running_processes` carries on instead of skipping: the same
        // warning-then-detail shape, a different outcome and wording.
        session
            .config_mut()
            .unwrap()
            .set("ignore_running_processes", "true")
            .unwrap();
        assert_eq!(
            check_not_running(&session, "app", RunningAction::Update).unwrap(),
            RunningCheck::Ignored
        );
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 4, "the second check appends");
            assert_eq!(events[2].0, "warn");
            assert_eq!(
                events[2].1,
                hok_i18n::t!("cmd.running_process_ignored", name = "app")
            );
            assert_eq!(events[3].0, "detail");
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `install_during_download`: a package is committed as soon as it is
    /// installable, even when an *earlier* plan position is still downloading.
    ///
    /// The pin is the event order plus the commit index: the first
    /// `PackageCommitStart` must come before `PackageDownloadDone` (emitted only
    /// once the whole batch has finished downloading) and must carry plan
    /// position 2 — the fast `alpha`, while `beta` at position 1 is still
    /// transferring. A contiguous-prefix consumer would have waited for `beta`,
    /// so this test fails without the dependency-aware schedule.
    #[tokio::test]
    async fn install_during_download_commits_before_the_batch_download_ends() {
        use crate::package::download_fragmented::test_server::spawn_range_server_delayed;
        use std::time::Duration;

        let root = crate::test_utils::tmpdir("install_during_download");
        let config_path = root.join("hok.json");
        let root_escaped = root.to_string_lossy().replace('\\', "\\\\");
        let cache_escaped = root.join("cache").to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            &config_path,
            format!(
                r#"{{"root_path": "{}", "cache_path": "{}", "install_during_download": true}}"#,
                root_escaped, cache_escaped
            ),
        )
        .unwrap();
        let session = Session::new_with(&config_path).unwrap();
        assert!(
            session.config().install_during_download(),
            "the test must actually run in pipelined mode"
        );

        // `alpha` answers immediately; `beta` keeps its GET back for long
        // enough that alpha's commit is certainly still in progress.
        let mut fast = spawn_range_server_delayed(
            b"alpha-payload".to_vec(),
            0,
            0,
            false,
            false,
            None,
            Duration::ZERO,
        );
        let mut slow = spawn_range_server_delayed(
            b"beta-payload".to_vec(),
            0,
            0,
            false,
            false,
            None,
            Duration::from_millis(600),
        );
        // The plan order hok resolves for this batch is `[beta, alpha]`, so the
        // delayed transfer belongs to the *first* position and the fast one to
        // the second: committing alpha first proves both "while the batch still
        // downloads" and "an independent later package is not held back".
        for (name, addr) in [("alpha", fast.addr), ("beta", slow.addr)] {
            crate::test_utils::write_bucket_manifest(
                &root,
                "main",
                name,
                &format!(r#"{{"version": "1.0.0", "url": "http://{addr}/{name}.bin"}}"#),
            );
        }

        let mut rx = session
            .event_bus()
            .receiver()
            .expect("event bus must be free");
        // Taking the receiver makes the session emit events, including the
        // transaction prompt — which blocks until a frontend answers it.
        let replies = session.event_bus().sender();
        let collector = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(event) = rx.recv().await {
                if matches!(event, Event::PromptTransactionNeedConfirm { .. }) {
                    let _ = replies
                        .send(Event::PromptTransactionNeedConfirmResult(true))
                        .await;
                }
                seen.push(event);
            }
            seen
        });

        tokio::time::timeout(
            Duration::from_secs(30),
            install(&session, &["alpha", "beta"], &[SyncOption::AssumeYes]),
        )
        .await
        .expect("the pipelined install must finish")
        .unwrap();
        drop(session);
        let seen = collector.await.unwrap();
        fast.shutdown();
        slow.shutdown();

        let kind = |e: &Event| match e {
            Event::PackageDownloadStart => "dl-start".to_owned(),
            Event::PackageDownloadInfo { .. } => "dl-info".to_owned(),
            Event::PackageDownloadPackageDone { ident } => format!("pkg-done {ident}"),
            Event::PackageDownloadDone => "dl-done".to_owned(),
            Event::PackageCommitStart { name, .. } => format!("commit-start {name}"),
            Event::PackageCommitDone { name, .. } => format!("commit-done {name}"),
            Event::PackageCommitFailed { name, .. } => format!("commit-fail {name}"),
            _ => "other".to_owned(),
        };
        let trace: Vec<String> = seen.iter().map(kind).collect();
        let first_commit = seen
            .iter()
            .position(|e| matches!(e, Event::PackageCommitStart { .. }))
            .expect("a commit must happen");
        let batch_done = seen
            .iter()
            .position(|e| matches!(e, Event::PackageDownloadDone))
            .expect("the download phase must close");
        assert!(
            first_commit < batch_done,
            "the first package must be committed while the batch is still downloading: {trace:?}"
        );
        let commits: Vec<(String, usize)> = seen
            .iter()
            .filter_map(|e| match e {
                Event::PackageCommitStart { name, index, .. } => Some((name.clone(), *index)),
                _ => None,
            })
            .collect();
        assert_eq!(
            commits,
            vec![("alpha".to_owned(), 2), ("beta".to_owned(), 1)],
            "the ready second package commits first, then the delayed first one: {trace:?}"
        );
        assert_eq!(
            seen.iter()
                .filter(|e| matches!(e, Event::PackageDownloadPackageDone { .. }))
                .count(),
            2,
            "one readiness event per package"
        );
        assert!(root.join("apps").join("alpha").join("1.0.0").is_dir());
        assert!(root.join("apps").join("beta").join("1.0.0").is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── pipelined commit schedule ────────────────────────────────────────

    /// A package carrying `deps`, for [`CommitSchedule`]'s plan-order rules.
    fn pkg_with_deps(name: &str, deps: &[&str]) -> Package {
        let deps = deps
            .iter()
            .map(|d| format!("\"{d}\""))
            .collect::<Vec<_>>()
            .join(",");
        Package::from(
            name,
            "main",
            crate::package::Manifest::from_json(
                name,
                &format!(r#"{{"version": "1.0.0", "depends": [{deps}]}}"#),
            )
            .unwrap(),
        )
    }

    /// A cached package must not wait for an unrelated, still-downloading
    /// package that merely sits earlier in the plan.
    #[test]
    fn a_ready_package_commits_ahead_of_an_unready_independent_one() {
        let a = pkg_with_deps("a", &[]);
        let b = pkg_with_deps("b", &["a"]);
        let c = pkg_with_deps("c", &[]);
        let mut schedule = CommitSchedule::new(&[&a, &b, &c]);

        assert_eq!(
            schedule.settle(2, true),
            vec![2],
            "an independent later position commits immediately"
        );
        assert!(
            schedule.settle(1, true).is_empty(),
            "a dependent stays put while its dependency is unresolved"
        );
        assert_eq!(
            schedule.settle(0, true),
            vec![0, 1],
            "the dependency goes first, its dependent right after"
        );
    }

    /// A failed transfer never commits, but must not strand the packages that
    /// depend on it — the batch commits everything that succeeded.
    #[test]
    fn a_failed_dependency_does_not_block_the_rest_of_the_batch() {
        let a = pkg_with_deps("a", &[]);
        let b = pkg_with_deps("b", &["a"]);
        let mut schedule = CommitSchedule::new(&[&a, &b]);

        assert!(
            schedule.settle(0, false).is_empty(),
            "the failed package is skipped"
        );
        assert_eq!(schedule.settle(1, true), vec![1]);
    }
}
