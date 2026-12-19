//! Unified event loop for package sync operations.
//!
//! Spawns a tokio task to receive events from libscoop's event bus while the
//! calling async task runs the sync operation. Download progress bars, cursor
//! management, and interactive prompts are handled here; all other event
//! rendering is delegated to an EventHandler.
//!
//! # Design
//!
//! - **Separation of concerns**: The loop handles only UI-critical interactions
//!   (progress bars, confirmations, candidate selection). All other events are
//!   forwarded to a user-provided EventHandler trait object.
//! - **Non-blocking**: Runs as a tokio task on the multi-thread runtime, so
//!   the sync operation (e.g. package_sync) can proceed concurrently without
//!   occupying a dedicated OS thread.
//! - **Cursor safety**: Uses CursorGuard (RAII) to hide the cursor during
//!   progress updates and restore it on panic, cancellation or normal exit.
//!
//! # Extending the Event Loop
//!
//! - **To add new interactive logic** (e.g., a new user prompt) **for all commands**:
//!   add a new match arm in run_event_loop for the corresponding Event variant.
//!   Remember to temporarily show the cursor (cursor::Show) before reading input.
//! - **To customise output for existing events** (e.g., log formatting) **without
//!   changing interactive behaviour**: implement a custom EventHandler and pass
//!   it to run_event_loop instead of using run_event_loop_default.
//! - **To change global defaults** (progress bars): modify
//!   run_event_loop_default as needed.
//!
//! # Important Notes
//!
//! - Always use `continue` after processing an event if you **do not** want the
//!   event to be passed to the EventHandler as well.
//! - Avoid long-running operations inside match arms; they block the event
//!   loop. Offload heavy work with spawn_blocking where needed.
//! - When sending responses back to libscoop via tx.send().await, ignore
//!   potential errors (the receiver may have closed) — use let _ = ... .
//! - Blocking stdin reads must not run directly in the async task (they would
//!   occupy a runtime worker thread); they are wrapped in
//!   tokio::task::spawn_blocking.

use crate::{cui, format, output};
use crossterm::{ExecutableCommand, cursor};
use libscoop::package::sync::Transaction;
use libscoop::{Event, EventHandler, Session};
use std::io::{IsTerminal, Write};

/// Script transcript flush cadence while the live block is on screen.
const SCRIPT_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(80);
/// Line threshold at which the buffered transcript flushes immediately.
const SCRIPT_FLUSH_LINES: usize = 16;

/// Flush buffered manifest-script output above the live block in one frame.
///
/// When no live block exists the lines are handed back to the normal output
/// path so a redirected / non-pipelined run still prints them on stdout.
fn flush_script_lines(bar: &std::sync::Mutex<cui::DownloadBar>) {
    let pending = bar.lock().unwrap_or_else(|e| e.into_inner()).flush_script();
    if let Some(lines) = pending {
        for line in lines {
            output::line(line);
        }
    }
}

/// RAII guard: hides cursor on construction, restores on drop.
///
/// Both edges only touch a terminal: with stdout redirected the escapes would
/// be written into the captured output (e.g. a `hok import` log), which is the
/// same defect as the exit-time restore in `bin/hok.rs`.
struct CursorGuard;
impl CursorGuard {
    fn hide() -> Self {
        if std::io::stdout().is_terminal() {
            let _ = std::io::stdout().execute(cursor::Hide);
        }
        CursorGuard
    }
}
impl Drop for CursorGuard {
    fn drop(&mut self) {
        if std::io::stdout().is_terminal() {
            let _ = std::io::stdout().execute(cursor::Show);
        }
    }
}

/// Run the unified event loop for a package sync operation.
///
/// Spawns a tokio task to process events while the calling async task calls
/// package::sync::sync (or equivalent).
///
/// The handler is called for each event to render output.
pub fn run_event_loop(
    session: &Session,
    mut handler: Box<dyn EventHandler>,
) -> tokio::task::JoinHandle<()> {
    // The outbound receiver is single-consumer (tokio::sync::mpsc), so it is
    // handed out exactly once here and moved into the task.
    let mut rx = session
        .event_bus()
        .receiver()
        .expect("event bus outbound receiver already taken");
    let tx = session.event_bus().sender();

    // The download/commit block: one renderer owns the terminal from the first
    // progress event to the end of the run. Permanent output is routed above it
    // (`output::set_live_screen`), so the pipelined install mode can commit a
    // package while the rest keep downloading without tearing the row down and
    // rebuilding it for every commit.
    let bar = std::sync::Arc::new(std::sync::Mutex::new(cui::DownloadBar::new()));
    output::set_live_screen(
        cui::DownloadBar::visible().then(|| bar.clone() as std::sync::Arc<dyn output::LiveScreen>),
    );

    tokio::spawn(async move {
        let _guard = CursorGuard::hide();
        let mut script_tick = tokio::time::interval(SCRIPT_FLUSH_INTERVAL);
        script_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // tokio::select! is the orchestration point between the backend event
        // stream, the transcript flush timer, and (in the prompt arms below)
        // the frontend's stdin input.
        loop {
            let event = tokio::select! {
                biased;
                maybe = rx.recv() => match maybe {
                    Some(e) => e,
                    // The session dropped its outbound sender: stop.
                    None => break,
                },
                _ = script_tick.tick() => {
                    flush_script_lines(&bar);
                    continue;
                }
            };
            match event {
                // PackageDownloadStart: on a terminal swallow so scoop_handler does
                // not print a separate "downloading..." status line that would sit
                // below the DownloadBar row (which starts on
                // PackageDownloadInfo). Off a TTY there is no bar, so fall through
                // to the handler, which prints a plain status line instead.
                Event::PackageDownloadStart => {
                    if cui::DownloadBar::visible() {
                        continue;
                    }
                }

                // Download starting: begin the single-line download progress.
                // The bar now also owns the inline verification display, so it
                // is told how many files this batch will hash.
                Event::PackageDownloadInfo {
                    packages,
                    verify_files,
                } => {
                    bar.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .begin(&packages, verify_files);
                    continue;
                }

                // Download progress — push per-package cumulative bytes into the
                // single download line.
                Event::PackageDownloadProgress(ref ctx) => {
                    bar.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .update(&ctx.ident, ctx.pkg_done);
                    continue;
                }

                // Inline verification advanced — folded into the same line
                // (`· verifying n/m` + the ✓/✗ tail), which is why it must not
                // be handed to the handler while the bar is live.
                Event::PackageVerifyProgress(ref ctx) => {
                    bar.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .update_verify(ctx);
                    continue;
                }

                // Integrity announcements go to whoever owns the terminal:
                // swallowed while the download line carries the state itself,
                // printed by the handler otherwise (batched tail pass, off-TTY).
                Event::PackageIntegrityCheckStart
                | Event::PackageIntegrityCheckProgress(_)
                | Event::PackageIntegrityCheckDone => {
                    if bar.lock().unwrap_or_else(|e| e.into_inner()).is_active() {
                        continue;
                    }
                }

                // Download phase finished: the transfer row leaves the screen.
                // A commit that started before the last transfer may still own
                // the progress row, and the block keeps it.
                Event::PackageDownloadDone => {
                    bar.lock().unwrap_or_else(|e| e.into_inner()).finish();
                    continue;
                }

                // Manifest-script output is permanent transcript, buffered and
                // flushed above the live block in batches (line threshold or
                // timer) rather than riding a transient row or repainting the
                // block once per line.
                Event::ScriptStdout(_) | Event::ScriptWarning(_) | Event::ScriptStderr(_) => {
                    let (stream, line) = match &event {
                        Event::ScriptStdout(line) => (output::ScriptStream::Info, line),
                        Event::ScriptWarning(line) => (output::ScriptStream::Warning, line),
                        Event::ScriptStderr(line) => (output::ScriptStream::Error, line),
                        _ => unreachable!("the arm matches exactly these three variants"),
                    };
                    let flush_now = {
                        let mut state = bar.lock().unwrap_or_else(|e| e.into_inner());
                        if state.live() {
                            state.script(format!("  {}", output::script_line(stream, line)));
                            Some(state.script_len() >= SCRIPT_FLUSH_LINES)
                        } else {
                            None
                        }
                    };
                    if let Some(flush_now) = flush_now {
                        if flush_now {
                            flush_script_lines(&bar);
                        }
                        continue;
                    }
                }

                // A stage boundary: flush pending script lines before the next
                // stage's output so transcript and extraction feedback keep
                // their actual order.
                Event::PackageExtractStart(_) | Event::ScriptDone { .. } => {
                    flush_script_lines(&bar);
                }

                // The package's commit is over: move its buffered script
                // transcript into the permanent output before the handler draws
                // the ✓/✗ closure, so the two read in the order they happened.
                Event::PackageCommitDone { .. } | Event::PackageCommitFailed { .. } => {
                    flush_script_lines(&bar);
                }

                // Interactive prompt: select from multiple package candidates
                Event::PromptPackageCandidate(ref pkgs) => {
                    // Non-empty by construction: resolve.rs only emits this
                    // when there is more than one candidate.
                    let name = pkgs[0].split_once('/').map(|x| x.1).unwrap_or(&pkgs[0]);
                    println!("{}\n", hok_i18n::t!("cmd.multiple_candidates", name = name));
                    for (i, pkg) in pkgs.iter().enumerate() {
                        println!("  {}: {}", i, pkg);
                    }
                    let pkgs_len = pkgs.len();

                    let _ = std::io::stdout().execute(cursor::Show);
                    let index = tokio::task::spawn_blocking(move || {
                        loop {
                            output::prompt(hok_i18n::t!("output.select_prompt"));
                            std::io::stdout().flush().unwrap();
                            let mut input = String::new();
                            // EOF/read error (piped/no input): fall back to the
                            // first candidate instead of spinning forever.
                            match std::io::stdin().read_line(&mut input) {
                                Ok(0) | Err(_) => break 0,
                                Ok(_) => {}
                            }
                            if let Ok(num) = input.trim().parse::<usize>()
                                && num < pkgs_len
                            {
                                break num;
                            }
                        }
                    })
                    .await
                    .unwrap_or(0);
                    let _ = std::io::stdout().execute(cursor::Hide);
                    let _ = tx.send(Event::PromptPackageCandidateResult(index)).await;
                    continue;
                }

                // Present the transaction: the plan always renders; the
                // frontend only waits for a Y/n answer when the gate is enabled
                // (see libscoop::package::sync::should_gate).
                Event::PromptTransactionNeedConfirm { transaction, gate } => {
                    print_transaction_plan(&transaction);
                    let answer = if gate {
                        let _ = std::io::stdout().execute(cursor::Show);
                        let a = tokio::task::spawn_blocking(output::prompt_yes_no)
                            .await
                            .unwrap_or(false);
                        let _ = std::io::stdout().execute(cursor::Hide);
                        a
                    } else {
                        true
                    };
                    let _ = tx
                        .send(Event::PromptTransactionNeedConfirmResult(answer))
                        .await;
                    continue;
                }

                // Sync done — end the loop. The "all apps are up to date"
                // message is the update command's concern (it knows whether
                // anything was upgradable), not the event loop's.
                Event::PackageSyncDone => {
                    // A cancelled or failed run can end without the commit
                    // boundary that normally flushes the transcript.
                    flush_script_lines(&bar);
                    break;
                }

                // Standalone download done — no install/update semantics.
                Event::DownloadDone => break,

                // All other events — delegate to the handler for rendering
                _ => {}
            }

            // Let the handler render this event
            handler.handle(&event);
        }

        // The run is over: permanent output goes back to its own streams (the
        // command's tail summary, a caller's error message, ...).
        output::set_live_screen(None);
        handler.on_finished();
    })
}

/// Render the transaction plan block (installed / upgraded / replaced /
/// removed lists + total download size). Always shown, regardless of whether
/// the confirmation gate is enabled.
fn print_transaction_plan(transaction: &Transaction) {
    if let Some(install) = transaction.install_view() {
        output::header(hok_i18n::t!("cmd.header_installed"));
        let out = install
            .iter()
            .map(|p| format!("{}-{}", p.ident(), p.version()))
            .collect::<Vec<_>>()
            .join("  ");
        println!("  {}", out);
    }

    if let Some(upgrade) = transaction.upgrade_view() {
        if transaction.install_view().is_some() {
            println!();
        }
        output::header(hok_i18n::t!("cmd.header_upgraded"));
        let out = upgrade
            .iter()
            // With `--force` packages at their current version
            // (no upgradable reference) are reinstalled too, so
            // fall back to the current version for display.
            .map(|p| {
                format!(
                    "{}-{}",
                    p.ident(),
                    p.upgradable_version().unwrap_or(p.version())
                )
            })
            .collect::<Vec<_>>()
            .join("  ");
        println!("  {}", out);
    }

    if let Some(replace) = transaction.replace_view() {
        if transaction.install_view().is_some() || transaction.upgrade_view().is_some() {
            println!();
        }
        output::header(hok_i18n::t!("cmd.header_replaced"));
        let out = replace
            .iter()
            .map(|p| format!("{}/{}", p.bucket(), p.name()))
            .collect::<Vec<_>>()
            .join("  ");
        println!("  {}", out);
    }

    if let Some(remove) = transaction.remove_view() {
        if transaction.install_view().is_some()
            || transaction.upgrade_view().is_some()
            || transaction.replace_view().is_some()
        {
            println!();
        }
        output::header(hok_i18n::t!("cmd.header_removed"));
        let out = remove
            .iter()
            .map(|p| format!("{}-{}", p.ident(), p.version()))
            .collect::<Vec<_>>()
            .join("  ");
        println!("  {}", out);
    }

    if let Some(download_size) = transaction.download_size() {
        if download_size.total > 0 {
            let out = format::humansize(download_size.total, true);
            if download_size.estimated {
                println!(
                    "\n{}",
                    hok_i18n::t!("cmd.total_download_size_estimated", size = out)
                );
            } else {
                println!("\n{}", hok_i18n::t!("cmd.total_download_size", size = out));
            }
        } else if download_size.estimated {
            // `estimated` means the HEAD probe could not size at least one
            // file, so a zero total says nothing about the cache. Claiming
            // "all cached" here is how an unreachable/403 URL got reported as a
            // cache hit right before the download failed; only a fully measured
            // zero total is a cache hit (same predicate as `sync_install`'s
            // offline decision).
            println!("\n{}", hok_i18n::t!("cmd.download_size_unknown"));
        } else {
            println!("\n{}", hok_i18n::t!("cmd.nothing_to_download"));
        }
    }
}

/// Convenience helper: runs the event loop with a default Scoop-style handler.
pub fn run_event_loop_default(session: &Session) -> tokio::task::JoinHandle<()> {
    run_event_loop(session, Box::new(crate::scoop_handler::ScoopHandler::new()))
}
