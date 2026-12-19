//! Console UI components for live progress display.
//!
//! Provides [`RowUI`] — a row-based status UI for spinners — and
//! [`DownloadBar`] — the single aggregate download line. Both are built on
//! [`RowEngine`], a small renderer over the terminal's cursor and erase
//! primitives.
//!
//! # Why not a progress-bar crate
//!
//! A third-party bar renderer draws its rows by padding each one to the full
//! terminal width and letting the terminal auto-wrap; the finished rows are
//! left behind as full-width lines. Those lines are *soft* wrapped, so a
//! terminal resize reflows them and copying a transcript joins them into one
//! long line. This renderer never depends on auto-wrap: every row is truncated
//! to the terminal width and terminated with an explicit `\r\n`, so the number
//! of rows a frame occupies is known exactly. A repaint erases exactly that
//! block (`MoveUp` + `EraseDisplay`), which also survives a resize: the block
//! height is recomputed from the previous frame's text at the *new* width.
//!
//! # Design
//!
//! - **No event loop coupling**: These are pure UI components. The event
//!   loop (`eventloop.rs`) calls into them; they do not know about events.
//! - **Best-effort rendering**: all writes ignore I/O errors; rendering
//!   failures are non-fatal.
//! - **Thread-safe**: the spinner ticker repaints from its own thread while the
//!   caller blocks on the work; rows live behind a `Mutex`.

use crate::format::{truncate_visual, visible_width};
use crate::output::{LiveScreen, style};
use libscoop::package::download::{PackageVerifyProgressContext, VerifyState};
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Repaint interval of the spinner ticker.
const TICK: Duration = Duration::from_millis(80);
/// Braille spinner frames (one column each).
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// DEC private mode 2026 — begin/end a synchronized update.
///
/// The terminal buffers everything between the markers and paints it as one
/// frame. Without them a repaint is visible as an empty block for one terminal
/// refresh: the erase reaches the screen before the "same" rows are redrawn.
/// Terminals that do not know the mode ignore it.
const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

// ── Renderer ────────────────────────────────────────────────────────────────

/// One live row: a spinner row (`spin`) or a plain in-place line.
struct Row {
    id: String,
    text: String,
    spin: bool,
}

impl Row {
    fn new(id: &str, text: impl Into<String>, spin: bool) -> Row {
        Row {
            id: id.to_owned(),
            text: text.into(),
            spin,
        }
    }
}

/// The renderer state shared between the caller and the spinner ticker.
struct State {
    out: Box<dyn Write + Send>,
    rows: Vec<Row>,
    /// Animation frame, advanced by the ticker.
    frame: usize,
    /// The rows drawn by the last frame, truncated to that frame's width.
    ///
    /// Their visual width at the *current* width gives the block height to
    /// erase, which is what makes a resize (and the wrap it causes) safe.
    drawn: Vec<String>,
    /// Width the `drawn` rows were truncated to; a change means the old rows
    /// may now wrap differently, so the next frame must erase before drawing.
    drawn_width: u16,
    /// Test hook: pin the terminal width instead of asking the console.
    width_override: Option<u16>,
}

impl State {
    fn width(&self) -> u16 {
        self.width_override
            .unwrap_or_else(|| crossterm::terminal::size().map(|(w, _)| w).unwrap_or(80))
            .max(2)
    }

    /// Rows occupied by the block drawn last time, at `width`.
    fn block_height(&self, width: u16) -> u16 {
        let width = width.max(1) as usize;
        self.rows_height(&self.drawn, width)
    }

    fn rows_height(&self, lines: &[String], width: usize) -> u16 {
        lines
            .iter()
            .map(|line| visible_width(line).max(1).div_ceil(width) as u16)
            .sum()
    }

    /// Erase the block drawn by the previous frame, leaving the cursor on its
    /// first row. Nothing is flushed here: the caller sends the erase and the
    /// redrawn rows as one frame.
    ///
    /// Erase each physical row of the block individually (`ESC[K`) instead of
    /// `ESC[0J` (erase display below): ConPTY expands `ESC[0J` into an
    /// erase-line + newline walk down to the bottom of the screen, repainting
    /// every row below the block on every frame. Physical rows are counted at
    /// the current width, so wrapped rows from a resize are erased too.
    fn clear_block(&mut self) {
        let height = self.block_height(self.width());
        if height == 0 {
            return;
        }
        let _ = write!(self.out, "\x1b[{height}A\r");
        for row in 0..height {
            let _ = write!(self.out, "\x1b[2K");
            if row + 1 < height {
                let _ = write!(self.out, "\x1b[1B\r");
            }
        }
        if height > 1 {
            let _ = write!(self.out, "\x1b[{}A\r", height - 1);
        }
        self.drawn.clear();
    }

    /// Render one row to the exact text that will be written.
    fn render(&self, row: &Row, limit: usize) -> String {
        let frame = SPINNER_FRAMES[self.frame % SPINNER_FRAMES.len()];
        let text = if row.spin {
            format!("{} {}", style::accent(frame), row.text)
        } else {
            row.text.clone()
        };
        truncate_visual(&one_line(&text), limit)
    }

    /// Draw the live rows below the cursor, erasing each line first. Used after
    /// the block was erased (first frame, resize, a row being closed).
    fn draw(&mut self) {
        let width = self.width();
        // Keep one column free: a row that exactly fills the last column makes
        // some terminals wrap before the explicit `\r\n`, adding a blank row.
        let limit = width.saturating_sub(1).max(1) as usize;
        let mut drawn = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let line = self.render(row, limit);
            let _ = write!(self.out, "\x1b[2K{line}\r\n");
            drawn.push(line);
        }
        self.drawn = drawn;
        self.drawn_width = width;
    }

    /// Repaint the live rows *in place*: move to the block's first row and
    /// overwrite every line, clearing only its tail (`ESC[K`).
    ///
    /// This is the steady-state path on purpose: erasing the block and then
    /// redrawing the same rows makes the terminal paint a frame with the line
    /// blanked, which reads as the whole line flickering. Overwriting never
    /// shows an empty line, it just swaps the glyphs.
    fn overwrite(&mut self, width: u16) {
        let height = self.rows_height(&self.drawn, width.max(1) as usize);
        if height == 0 {
            self.draw();
            return;
        }
        let limit = width.saturating_sub(1).max(1) as usize;
        let _ = write!(self.out, "\x1b[{height}A\r");
        let mut drawn = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let line = self.render(row, limit);
            let _ = write!(self.out, "{line}\x1b[K\r\n");
            drawn.push(line);
        }
        // Only reachable if a row was dropped without the clear path; erase the
        // lines the previous frame had below the ones just written.
        for _ in drawn.len()..self.drawn.len() {
            let _ = write!(self.out, "\x1b[K\r\n");
        }
        self.drawn = drawn;
        self.drawn_width = width;
    }

    fn refresh(&mut self) {
        let width = self.width();
        let _ = write!(self.out, "{SYNC_BEGIN}");
        if width == self.drawn_width && !self.drawn.is_empty() {
            self.overwrite(width);
        } else {
            self.clear_block();
            self.draw();
        }
        let _ = write!(self.out, "{SYNC_END}");
        let _ = self.out.flush();
    }

    /// Print a permanent line above the live rows, then redraw them.
    fn print_above(&mut self, line: &str) {
        self.print_above_lines(std::iter::once(line));
    }

    /// Print a run of permanent lines above the live rows in one frame.
    ///
    /// A burst (a package's buffered script transcript) is erased and redrawn
    /// once instead of once per line, so the block under it never flickers
    /// line by line.
    fn print_above_lines<'a>(&mut self, lines: impl IntoIterator<Item = &'a str>) {
        let _ = write!(self.out, "{SYNC_BEGIN}");
        let had_block = !self.drawn.is_empty();
        if had_block {
            self.clear_block();
        }
        for line in lines {
            let _ = write!(self.out, "{}\r\n", one_line(line));
        }
        if !self.rows.is_empty() {
            self.draw();
        }
        let _ = write!(self.out, "{SYNC_END}");
        let _ = self.out.flush();
    }

    /// Drop the live rows from the screen (the block ends as it started).
    fn clear(&mut self) {
        self.clear_block();
        let _ = self.out.flush();
    }

    /// Erase the drawn block and repaint the rows that remain.
    ///
    /// Used when a row is dropped while others are still live: the block height
    /// changes, so the steady-state in-place `overwrite` (which assumes the
    /// same height) would leave a stale line behind.
    fn reflow(&mut self) {
        let _ = write!(self.out, "{SYNC_BEGIN}");
        if !self.drawn.is_empty() {
            self.clear_block();
        }
        if !self.rows.is_empty() {
            self.draw();
        }
        let _ = write!(self.out, "{SYNC_END}");
        let _ = self.out.flush();
    }

    /// Repaint one row in place, leaving the other live rows untouched.
    ///
    /// The cursor sits on the line below the block and every rendered row is a
    /// single physical line (truncated to `width - 1`), so row `index` starts
    /// `drawn.len() - index` lines above: move up, overwrite that row, move
    /// back down to the block's bottom. A download progress update therefore
    /// never redraws the commit's progress/script row beneath it.
    fn repaint_row(&mut self, index: usize) {
        let width = self.width();
        if width != self.drawn_width || self.drawn.len() != self.rows.len() || self.drawn.is_empty()
        {
            self.refresh();
            return;
        }
        let limit = width.saturating_sub(1).max(1) as usize;
        let line = self.render(&self.rows[index], limit);
        if self.drawn[index] == line {
            return;
        }
        let up = self.drawn.len() - index;
        let _ = write!(
            self.out,
            "{SYNC_BEGIN}\x1b[{up}A\r{line}\x1b[K\r\x1b[{up}B{SYNC_END}"
        );
        self.drawn[index] = line;
        let _ = self.out.flush();
    }

    fn set_row(&mut self, id: &str, text: impl Into<String>, spin: bool) {
        let text = text.into();
        match self.rows.iter().position(|row| row.id == id) {
            Some(index) => {
                let row = &mut self.rows[index];
                if row.text == text && row.spin == spin {
                    return;
                }
                row.text = text;
                row.spin = spin;
                self.repaint_row(index);
            }
            None => {
                self.rows.push(Row::new(id, text, spin));
                self.refresh();
            }
        }
    }

    fn remove_row(&mut self, id: &str) -> bool {
        let before = self.rows.len();
        self.rows.retain(|row| row.id != id);
        self.rows.len() != before
    }
}

/// Replace control characters that would break the renderer's row arithmetic.
///
/// A message can carry a backend error verbatim (`libgit2` reports multi-line
/// errors), and an embedded newline would turn one row into two without the
/// renderer knowing. SGR escapes (`\x1b`) are kept: they are the styling.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            '\x1b' => '\x1b',
            c if (c as u32) < 0x20 || c == '\x7f' => ' ',
            c => c,
        })
        .collect()
}

fn spawn_ticker(state: Arc<Mutex<State>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(TICK);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let mut state = state.lock().unwrap();
            if state.rows.is_empty() {
                continue;
            }
            state.frame += 1;
            state.refresh();
        }
    })
}

// ── RowUI ───────────────────────────────────────────────────────────────────

/// Shared row-based status UI.
///
/// Rows are keyed by an identifier (`id`). A row is created lazily by
/// [`start`](RowUI::start) (a spinner), updated in place, and closed by
/// [`done`](RowUI::done) / [`fail`](RowUI::fail), which scrolls its finished
/// line up into the transcript.
///
/// For the download stage's *single* cross-package progress line, see
/// [`DownloadBar`].
pub struct RowUI {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
    terminal: bool,
    labels: HashMap<String, String>,
}

impl RowUI {
    pub fn new() -> RowUI {
        RowUI::with_stream(Stream::Stderr)
    }

    /// Rows whose *finished lines are the command's output*, so every row and
    /// every [`println`](RowUI::println) call lands on **stdout**.
    ///
    /// [`new`](RowUI::new) draws on stderr, which is right for a progress
    /// indicator that accompanies a stdout transcript (`bucket update`) but
    /// wrong for a report command: the results would go to stderr and a
    /// redirected run would lose them. Off a terminal nothing is drawn at all,
    /// so a caller that must keep its output in a pipe still needs its own
    /// fallback (that is what `BucketRows::Plain` exists for).
    pub fn on_stdout() -> RowUI {
        RowUI::with_stream(Stream::Stdout)
    }

    fn with_stream(stream: Stream) -> RowUI {
        let terminal = match stream {
            Stream::Stdout => std::io::stdout().is_terminal(),
            Stream::Stderr => std::io::stderr().is_terminal(),
        };
        let out: Box<dyn Write + Send> = match stream {
            Stream::Stdout => Box::new(std::io::stdout()),
            Stream::Stderr => Box::new(std::io::stderr()),
        };
        let state = Arc::new(Mutex::new(State {
            out,
            rows: Vec::new(),
            frame: 0,
            drawn: Vec::new(),
            drawn_width: 0,
            width_override: None,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let ticker = terminal.then(|| spawn_ticker(Arc::clone(&state), Arc::clone(&stop)));
        RowUI {
            state,
            stop,
            ticker,
            terminal,
            labels: HashMap::new(),
        }
    }

    /// Start a spinner row for `id` (no-op if already running).
    pub fn start(&mut self, id: &str) {
        if !self.terminal || self.labels.contains_key(id) {
            return;
        }
        self.labels.insert(id.to_owned(), id.to_owned());
        self.state.lock().unwrap().set_row(id, id, true);
    }

    /// Update (or lazily create) the spinner row `id` with a new message.
    pub fn set_spin(&mut self, id: &str, msg: impl AsRef<str>) {
        if !self.terminal {
            return;
        }
        if !self.labels.contains_key(id) {
            self.labels.insert(id.to_owned(), id.to_owned());
        }
        self.state.lock().unwrap().set_row(id, msg.as_ref(), true);
    }

    /// Close `id` with a success marker.
    pub fn done(&mut self, id: &str) {
        let label = self
            .labels
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_owned());
        self.done_with(id, &label);
    }

    /// Close `id` with a custom success message.
    pub fn done_with(&mut self, id: &str, msg: impl AsRef<str>) {
        if !self.terminal {
            return;
        }
        self.labels.remove(id);
        let mut state = self.state.lock().unwrap();
        if !state.remove_row(id) {
            return;
        }
        state.print_above(&format!(
            "{} {}",
            style::success("✓"),
            style::success(msg.as_ref())
        ));
    }

    /// Close `id` with a failure marker and message.
    pub fn fail(&mut self, id: &str, err: &str) {
        if !self.terminal {
            return;
        }
        let label = self.labels.remove(id).unwrap_or_else(|| id.to_owned());
        let mut state = self.state.lock().unwrap();
        // A failure is printed even when no row was ever opened for it: a
        // bucket that dies before its "started" event must not lose its only
        // trace on a terminal (the pipe path already prints it).
        state.remove_row(id);
        state.print_above(&format!(
            "{} {} ({})",
            style::danger_bold("✗"),
            style::emphasis(label),
            style::danger(err)
        ));
    }

    /// Finish and clear any rows still running.
    pub fn finish_all(&mut self) {
        if !self.terminal {
            return;
        }
        self.labels.clear();
        let mut state = self.state.lock().unwrap();
        state.rows.clear();
        state.clear();
    }

    /// Print a standalone note above the rows, without disturbing them.
    ///
    /// Used for a bucket that was never attempted (no spinner row was opened
    /// for it): the line lands above every live row.
    pub fn note(&self, msg: impl AsRef<str>) {
        if !self.terminal {
            return;
        }
        self.state
            .lock()
            .unwrap()
            .print_above(&format!("  {}", style::dim(msg.as_ref())));
    }

    /// Print an already-rendered line above the rows, verbatim.
    ///
    /// The raw counterpart of [`note`](RowUI::note): no indent and no dim, so a
    /// finished result line keeps the colours its own renderer chose
    /// (`output::result_line` and friends).
    ///
    /// ⚠️ Nothing is drawn off a terminal, so this swallows the line there — a
    /// caller that must keep its output in a pipe has to fall back to
    /// `println!` (that is what `BucketRows::Plain` exists for).
    pub fn println(&self, line: impl AsRef<str>) {
        if !self.terminal {
            return;
        }
        self.state.lock().unwrap().print_above(line.as_ref());
    }
}

impl Drop for RowUI {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
        let mut state = self.state.lock().unwrap();
        state.rows.clear();
        state.clear();
    }
}

/// Which stream the rows are drawn on.
#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

// ── BucketRows ──────────────────────────────────────────────────────────────

/// Bucket-update progress rows: live spinners on a terminal, plain lines in a
/// pipe.
///
/// The renderer draws nothing when the stream is not a terminal, so a failed
/// bucket pull would disappear from piped / CI output — the one line that must
/// not be lost. The plain mode therefore prints exactly the rows that carry
/// information (skipped, failed) and stays silent for the running / successful
/// ones, which on a terminal are the transient spinners.
pub enum BucketRows {
    /// Live spinner rows, one per bucket (a terminal).
    Rich(RowUI),
    /// Plain lines, failures and skips only (a pipe).
    Plain,
}

impl BucketRows {
    /// Pick the renderer for the current output stream.
    pub fn new(terminal: bool) -> BucketRows {
        if terminal {
            BucketRows::Rich(RowUI::new())
        } else {
            BucketRows::Plain
        }
    }

    /// Start a spinner row for `id` (terminal only).
    pub fn start(&mut self, id: &str) {
        if let BucketRows::Rich(ui) = self {
            ui.start(id);
        }
    }

    /// Finish `id` successfully (terminal only).
    pub fn done(&mut self, id: &str) {
        if let BucketRows::Rich(ui) = self {
            ui.done(id);
        }
    }

    /// Report a failed bucket update.
    ///
    /// `err` is the raw backend error (the terminal row renders it in
    /// parentheses); `message` is the localized one-line description the plain
    /// mode prints.
    pub fn fail(&mut self, id: &str, err: &str, message: &str) {
        match self {
            BucketRows::Rich(ui) => ui.fail(id, err),
            BucketRows::Plain => {
                println!("  {} {}", style::danger_bold("✗"), style::danger(message))
            }
        }
    }

    /// Report a bucket that was not updated at all, in either mode.
    pub fn skip(&self, message: &str) {
        match self {
            BucketRows::Rich(ui) => ui.note(message),
            BucketRows::Plain => println!("  {}", style::dim(message)),
        }
    }

    /// Finish and clear any rows still running (terminal only).
    pub fn finish_all(&mut self) {
        if let BucketRows::Rich(ui) = self {
            ui.finish_all();
        }
    }
}

// ── DownloadBar ─────────────────────────────────────────────────────────────

/// The live block of the download / commit phase: one aggregate download row,
/// plus the transient progress row of the package being committed.
///
/// Used by the download stage to show one self-updating line like:
///
///   downloading 1/3 · verifying 1/5  3.60 GB ████████░░░░░░░░ 61%  ▸ git ✓ · ffmpeg 45%
///
/// Verification runs *inside* the download phase (each file is hashed as it
/// lands), so the line carries its state instead of letting status lines fight
/// for the terminal. The `· verifying n/m` segment only appears when the batch
/// hashes files inline, and a package leaves the line once its hash passes (or
/// as soon as its bytes are in, with verification off); a failure keeps its ✗.
///
/// Install-while-downloading (`install_during_download`) commits a package the
/// moment its own transfer finishes, while the rest keep downloading, so the
/// commit transcript and the download row are live at the same time. Both live
/// rows share this one renderer: permanent lines (commit headers, closures,
/// script output, warnings) are drawn *above* the block through the
/// [`LiveScreen`] implementation installed by the event loop, and the
/// extracting counter ([`progress`](DownloadBar::progress)) is drawn *above*
/// the download row. The download row is always preceded by one blank spacer
/// row, so it stands apart from the transcript / extraction row above it.
/// Settling the counter
/// ([`progress_settle`](DownloadBar::progress_settle)) turns it into a
/// permanent line in place instead of jumping over the download row.
///
/// Call [`begin`], then [`update`] / [`update_verify`] on the progress events,
/// and [`finish`] when the whole batch has transferred. The block is drawn on
/// **stderr**, and only when both streams are terminals: a redirected stdout
/// means the run wants a plain log, and a redirected stderr would receive the
/// cursor escapes instead of a screen.
pub struct DownloadBar {
    state: State,
    active: bool,
    /// ident -> total bytes to download.
    pkgs: Vec<(String, u64)>,
    /// ident -> bytes downloaded so far.
    done: HashMap<String, u64>,
    /// Files this batch will hash inline (0 = the `· verifying` segment is off).
    verify_total: u32,
    /// Files hashed so far across the batch.
    verify_done: u32,
    /// ident -> verification state, from its first verify event on.
    verify: HashMap<String, VerifyState>,
    /// Manifest-script output held back while the block is live.
    ///
    /// The transcript is flushed above the block when the package's commit
    /// ends; meanwhile only the newest line rides the transient row.
    script: Vec<String>,
}

impl DownloadBar {
    pub fn new() -> DownloadBar {
        DownloadBar {
            state: State {
                out: Box::new(std::io::stderr()),
                rows: Vec::new(),
                frame: 0,
                drawn: Vec::new(),
                drawn_width: 0,
                width_override: None,
            },
            active: false,
            pkgs: Vec::new(),
            done: HashMap::new(),
            verify_total: 0,
            verify_done: 0,
            verify: HashMap::new(),
            script: Vec::new(),
        }
    }

    /// Whether the live block will be shown at all.
    ///
    /// Both streams must be terminals: the block is drawn on stderr, so a
    /// redirected stderr would receive the cursor escapes instead of a screen,
    /// while a redirected stdout says the run wants a plain log rather than a
    /// live display. Off a terminal nothing is drawn, so the event loop can
    /// fall back to the handler's plain status lines instead of swallowing
    /// them.
    pub fn visible() -> bool {
        std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
    }

    /// Whether an aggregate row is currently being drawn.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Whether any row of the block is on screen — the download row or a
    /// commit's progress row. Permanent output may only be printed above the
    /// rows while this holds.
    pub fn live(&self) -> bool {
        self.active || !self.state.drawn.is_empty()
    }

    /// Start drawing the download row for `packages` (`(ident, total_bytes)`),
    /// showing `verify_files` as the `· verifying 0/n` denominator.
    ///
    /// A no-op (no row is created) when `packages` is empty or stdout is not a
    /// terminal — nothing would be drawn anyway, so skipping avoids an inert
    /// row.
    pub fn begin(&mut self, packages: &[(String, u64)], verify_files: u32) {
        self.pkgs.clear();
        self.done.clear();
        self.verify.clear();
        self.verify_total = verify_files;
        self.verify_done = 0;
        if packages.is_empty() || !DownloadBar::visible() {
            // A previous line (another package's download) must not survive a
            // batch that draws nothing. The progress row of a commit that is
            // still running stays: it belongs to the install, not the batch.
            self.active = false;
            let mut changed = self.state.remove_row("download");
            changed |= self.state.remove_row("download-gap");
            if changed {
                self.state.reflow();
            }
            return;
        }
        self.pkgs = packages.to_vec();
        self.active = true;
        let text = self.line();
        self.show_download_row(text);
    }

    /// Create or update the download row with its leading blank spacer.
    ///
    /// The download bar is always preceded by one blank row so it stands
    /// apart from the transcript / extraction row above it. A commit that
    /// already opened its progress row keeps it above this spacer.
    fn show_download_row(&mut self, text: String) {
        if !self.state.rows.iter().any(|r| r.id == "download-gap") {
            if let Some(dl) = self.state.rows.iter().position(|r| r.id == "download") {
                self.state
                    .rows
                    .insert(dl, Row::new("download-gap", "", false));
            } else {
                self.state.rows.push(Row::new("download-gap", "", false));
            }
        }
        match self.state.rows.iter().position(|r| r.id == "download") {
            Some(index) => {
                self.state.rows[index].text = text;
                self.state.rows[index].spin = false;
            }
            None => self.state.rows.push(Row::new("download", text, false)),
        }
        self.state.refresh();
    }

    /// Report that `ident` has `done` bytes downloaded (package cumulative).
    pub fn update(&mut self, ident: &str, done: u64) {
        if !self.is_active() {
            return;
        }
        self.done.insert(ident.to_owned(), done);
        let text = self.line();
        self.state.set_row("download", text, false);
    }

    /// Fold one inline-verification event into the line: the batch counter and
    /// the package's state (checking / passed / failed).
    pub fn update_verify(&mut self, ctx: &PackageVerifyProgressContext) {
        if !self.is_active() {
            return;
        }
        // The backend computes both, so its numbers win: they stay consistent
        // with what the hashing tasks actually counted.
        self.verify_done = ctx.done;
        self.verify_total = ctx.total;
        self.verify.insert(ctx.ident.clone(), ctx.state);
        let text = self.line();
        self.state.set_row("download", text, false);
    }

    /// Show (or update) the transient progress row *above* the download row —
    /// the extracting counter of the package currently being committed. The
    /// download bar's own spacer stays directly before the download row.
    pub fn progress(&mut self, text: &str) {
        if let Some(index) = self.state.rows.iter().position(|r| r.id == "progress") {
            if self.state.rows[index].text == text {
                return;
            }
            self.state.rows[index].text = text.to_owned();
            self.state.repaint_row(index);
            return;
        }
        if let Some(gap) = self.state.rows.iter().position(|r| r.id == "download-gap") {
            self.state
                .rows
                .insert(gap, Row::new("progress", text, false));
        } else if let Some(dl) = self.state.rows.iter().position(|r| r.id == "download") {
            self.state
                .rows
                .insert(dl, Row::new("progress", text, false));
        } else {
            self.state.rows.push(Row::new("progress", text, false));
        }
        self.state.refresh();
    }

    /// Drop the transient progress row, keeping the download row (and its
    /// leading blank spacer) unchanged.
    pub fn progress_end(&mut self) {
        if self.state.remove_row("progress") {
            self.state.reflow();
        }
    }

    /// Turn the transient progress row into a permanent line above the
    /// remaining live rows in one frame: the extraction detail stays where it
    /// was, and the download bar (with its spacer) stays below it.
    pub fn progress_settle(&mut self, text: &str) -> bool {
        if self.state.drawn.is_empty() || !self.state.remove_row("progress") {
            return false;
        }
        self.state.print_above_lines(std::iter::once(text));
        true
    }

    /// Buffer one manifest-script line for the package's transcript.
    ///
    /// Script output is permanent output: it belongs in scrollback, not in a
    /// transient live row. Lines are buffered here and flushed in one frame
    /// (the event loop flushes on a short timer / line threshold and at the
    /// package's commit boundary), so a chatty script does not tear the live
    /// block once per line while every line still survives the run.
    pub fn script(&mut self, text: impl AsRef<str>) {
        self.script.push(text.as_ref().to_owned());
    }

    /// Number of script lines waiting in the transcript buffer.
    pub fn script_len(&self) -> usize {
        self.script.len()
    }

    /// Flush the buffered script transcript above the live rows in one frame.
    ///
    /// Returns the lines instead when there is no live block to draw above
    /// (the caller then prints them through its normal permanent-output path);
    /// this keeps redirected / non-pipelined runs on stdout.
    pub fn flush_script(&mut self) -> Option<Vec<String>> {
        if self.script.is_empty() {
            return None;
        }
        let lines = std::mem::take(&mut self.script);
        if self.state.drawn.is_empty() {
            return Some(lines);
        }
        self.state
            .print_above_lines(lines.iter().map(String::as_str));
        None
    }

    /// Draw a one-off status line *above* the active bar.
    pub fn note(&mut self, msg: impl AsRef<str>) {
        if self.live() {
            self.state.print_above(msg.as_ref());
        }
    }

    /// Remove the download row (the batch transferred everything) and reset its
    /// state. A commit's progress row may still be live — it is left alone.
    pub fn finish(&mut self) {
        self.pkgs.clear();
        self.done.clear();
        self.verify.clear();
        self.verify_done = 0;
        self.verify_total = 0;
        if self.active {
            self.active = false;
            let mut changed = self.state.remove_row("download");
            // The spacer belongs to the download bar; a live progress row
            // remains on its own.
            changed |= self.state.remove_row("download-gap");
            if changed {
                self.state.reflow();
            }
        }
    }

    /// The composed line, independent of the terminal so it can be tested:
    /// `  downloading 1/2 · verifying 3/4 15 MB ████░░ 45% ▸ git verifying · node 45%`.
    fn line(&self) -> String {
        let grand: u64 = self.pkgs.iter().map(|(_, t)| t).sum();
        let done_sum: u64 = self.done.values().sum();
        let total = self.pkgs.len();

        // The `n/m` pair counts packages still downloading; the tail lists
        // every package that still has something to report — bytes arriving, a
        // hash running, or a failure. A package whose hash passed has nothing
        // left to say and leaves the tail: letting it stay would grow the line
        // with finished packages until the truncation at the terminal width cut
        // the still-downloading ones off the end.
        let mut downloading = 0usize;
        let mut visible: Vec<(&str, u64, u64)> = Vec::new();
        for (id, t) in &self.pkgs {
            let d = self.done.get(id.as_str()).copied().unwrap_or(0);
            if d < *t {
                downloading += 1;
            } else if self.verify_total == 0
                || matches!(self.verify.get(id.as_str()), Some(VerifyState::Passed))
            {
                // Bytes in and nothing left to wait for: either this batch does
                // not hash, or this package's hash already passed.
                continue;
            }
            visible.push((id.as_str(), d, *t));
        }
        visible.sort_by(|a, b| {
            let pa = a.1 as f64 / a.2.max(1) as f64;
            let pb = b.1 as f64 / b.2.max(1) as f64;
            pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
        });

        // Overall percent (byte-based: it belongs to the download phase).
        //
        // Clamped: a fanned-out file reports each chunk's bytes as they land,
        // and a chunk that exhausts its retries is re-fetched by the serial
        // fallback, so the running total can briefly exceed the batch's grand
        // total. Byte counts are a progress estimate, not an accounting ledger
        // — the bar must never print more than 100%.
        let pct = (done_sum * 100).checked_div(grand).unwrap_or(0).min(100);

        // Package states: percentage while the bytes are still arriving, then
        // the verification state — `git verifying · node ✗ · ffmpeg 45%`.
        let list = visible
            .iter()
            .map(|(id, d, t)| {
                // 只取 '/' 之后的部分作为包名，若无 '/' 则保留原字符串
                let pkg_name = id.split_once('/').map(|(_, name)| name).unwrap_or(id);
                let name = style::accent(pkg_name);
                match self.verify.get(*id) {
                    // A failure wins over the percentage: a dead download never
                    // reaches its byte total, so the byte-based branch below
                    // would freeze it on a stale percentage instead of ✗.
                    Some(VerifyState::Failed) => format!("{} {}", name, style::danger("✗")),
                    _ if d < t => format!("{} {p}%", name, p = ((*d * 100) / (*t).max(1)).min(100)),
                    // Bytes are in; the hash result has not arrived yet.
                    _ => format!("{} {}", name, style::dim(hok_i18n::t!("detail.verifying"))),
                }
            })
            .collect::<Vec<_>>()
            .join(" \u{00b7} ");

        let label = hok_i18n::t!("cmd.downloading").to_string();
        // `· verifying 1/5` — only while this batch hashes files inline.
        let verify_segment = if self.verify_total > 0 {
            format!(
                " \u{00b7} {}",
                hok_i18n::t!(
                    "cmd.verifying_count",
                    done = self.verify_done,
                    total = self.verify_total
                )
            )
        } else {
            String::new()
        };

        // Bar: accent-filled blocks + dim remaining.
        const BAR_W: u64 = 16;
        let filled = (pct * BAR_W) / 100;
        let filled = filled.min(BAR_W);
        let bar_txt = format!(
            "{}{}",
            style::accent("█".repeat(filled as usize)),
            style::dim("░".repeat((BAR_W - filled) as usize)),
        );

        let total_bytes = crate::format::humansize(grand, true);
        let tail = if list.is_empty() {
            String::new()
        } else {
            format!(" \u{25b8} {list}")
        };
        // Compact single line: label count/total · verifying segment · total
        // bytes · bar · pct · list, separated by single spaces (no width
        // padding) so it stays tight.
        format!(
            "  {label} {downloading}/{total}{verify_segment} {total_bytes} {bar_txt} {pct}%{tail}",
            label = label,
            downloading = downloading,
            total = total,
            verify_segment = verify_segment,
            total_bytes = total_bytes,
            bar_txt = bar_txt,
            pct = pct,
            tail = tail,
        )
    }
}

/// The block as a permanent-output sink.
///
/// Installed by the sync event loop for the duration of the download phase.
/// Every method reports `false` when nothing is drawn, which is what sends the
/// line back to its own stream (a redirected run, or a phase that draws no
/// rows at all).
impl LiveScreen for Mutex<DownloadBar> {
    fn line(&self, text: &str) -> bool {
        let mut bar = self.lock().unwrap_or_else(|e| e.into_inner());
        if !bar.live() {
            return false;
        }
        bar.note(text);
        true
    }

    fn progress(&self, text: &str) -> bool {
        if !DownloadBar::visible() {
            return false;
        }
        self.lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress(text);
        true
    }

    fn progress_end(&self) -> bool {
        if !DownloadBar::visible() {
            return false;
        }
        self.lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress_end();
        true
    }

    fn progress_settle(&self, text: &str) -> bool {
        if !DownloadBar::visible() {
            return false;
        }
        self.lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress_settle(text)
    }
}

impl Drop for DownloadBar {
    fn drop(&mut self) {
        // A command that errors out mid-download must not leave any of the
        // transient rows behind.
        self.active = false;
        self.state.rows.clear();
        self.state.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A bar in a known state: `git` fully downloaded and being hashed, `7zip`
    /// still downloading, with `verify_total` files in the batch.
    fn prepared_bar() -> DownloadBar {
        let mut bar = DownloadBar::new();
        bar.pkgs = vec![("main/git".to_owned(), 100), ("main/7zip".to_owned(), 100)];
        bar.done.insert("main/git".to_owned(), 100);
        bar.done.insert("main/7zip".to_owned(), 45);
        bar.verify_total = 4;
        bar.verify_done = 3;
        bar.verify
            .insert("main/git".to_owned(), VerifyState::Checking);
        bar
    }

    /// The one-line shape: downloading count, verifying counter, a package
    /// whose bytes are in (still being hashed) and the downloading package's
    /// percentage. The words are localized, so only the structural markers are
    /// asserted.
    #[test]
    fn line_folds_verification_into_the_download_line() {
        let line = prepared_bar().line();
        assert!(line.contains("1/2"), "downloading count: {line}");
        assert!(line.contains("3/4"), "verifying counter: {line}");
        assert!(line.contains("git"), "bytes-in package stays: {line}");
        assert!(line.contains("45%"), "downloading package keeps %: {line}");
    }

    /// A package whose hash passed has nothing left to report: it leaves the
    /// tail, or a long batch would fill the line with `✓` and the truncation at
    /// the terminal width would cut the still-downloading packages off the end.
    #[test]
    fn a_verified_package_leaves_the_tail() {
        let mut bar = prepared_bar();
        bar.verify
            .insert("main/git".to_owned(), VerifyState::Passed);
        let line = bar.line();
        assert!(!line.contains("git"), "verified package left: {line}");
        assert!(line.contains("7zip"), "in-flight package stays: {line}");
        assert!(
            line.contains("1/2"),
            "the batch counter is unchanged: {line}"
        );
    }

    /// A package whose bytes are in but whose result has not arrived yet is
    /// shown as being verified, not silently dropped.
    #[test]
    fn line_keeps_a_package_until_it_is_verified() {
        let mut bar = prepared_bar();
        bar.verify
            .insert("main/git".to_owned(), VerifyState::Checking);
        let line = bar.line();
        assert!(line.contains("git"), "still listed: {line}");
        assert!(!line.contains('✓'), "no result yet: {line}");

        bar.verify
            .insert("main/git".to_owned(), VerifyState::Failed);
        let line = bar.line();
        assert!(line.contains('✗'), "failed package marked: {line}");
    }

    /// A package that died mid-download keeps a percentage below its total —
    /// the mark has to win, or the line would show a stale percentage instead
    /// of ✗.
    #[test]
    fn line_marks_a_download_that_died_below_its_total() {
        let mut bar = prepared_bar();
        bar.verify
            .insert("main/7zip".to_owned(), VerifyState::Failed);
        let line = bar.line();
        assert!(line.contains('✗'), "failed download marked: {line}");
        assert!(!line.contains("45%"), "no stale percentage: {line}");
    }

    /// Without inline verification the line keeps its original shape: no
    /// `· verifying` segment, and a finished package leaves the line.
    #[test]
    fn line_without_verification_matches_the_original_shape() {
        let mut bar = prepared_bar();
        bar.verify_total = 0;
        bar.verify_done = 0;
        bar.verify.clear();
        let line = bar.line();
        assert!(!line.contains("/4"), "no verifying segment: {line}");
        // `git` finished downloading and has no state to display.
        assert!(!line.contains("git"), "finished package left: {line}");
        assert!(line.contains("7zip"), "downloading package stays: {line}");
    }

    // ── renderer ────────────────────────────────────────────────────────────

    /// A `Write` sink the test can read back.
    #[derive(Clone)]
    struct SharedBuf {
        data: Arc<Mutex<Vec<u8>>>,
        flushes: Arc<AtomicUsize>,
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.data.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    fn test_state(width: u16) -> (State, SharedBuf) {
        let buf = SharedBuf {
            data: Arc::new(Mutex::new(Vec::new())),
            flushes: Arc::new(AtomicUsize::new(0)),
        };
        (
            State {
                out: Box::new(buf.clone()),
                rows: Vec::new(),
                frame: 0,
                drawn: Vec::new(),
                drawn_width: 0,
                width_override: Some(width),
            },
            buf,
        )
    }

    fn drain(buf: &SharedBuf) -> String {
        let mut bytes = buf.data.lock().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        bytes.clear();
        text
    }

    fn flush_count(buf: &SharedBuf) -> usize {
        buf.flushes.load(Ordering::Relaxed)
    }

    /// Each row ends with an explicit `\r\n` and is never padded to the
    /// terminal width — that padding is what turned transcripts into
    /// full-width soft-wrapped lines.
    #[test]
    fn draw_terminates_rows_with_crlf_and_never_pads() {
        let (mut state, buf) = test_state(40);
        state.rows = vec![Row::new("a", "alpha", false), Row::new("b", "beta", false)];
        state.draw();
        assert_eq!(drain(&buf), "\x1b[2Kalpha\r\n\x1b[2Kbeta\r\n");
        assert_eq!(state.drawn, vec!["alpha".to_owned(), "beta".to_owned()]);
    }

    /// A row wider than the terminal is truncated (CJK-aware), never wrapped.
    #[test]
    fn draw_truncates_rows_to_the_terminal_width() {
        let (mut state, buf) = test_state(10);
        state.rows = vec![Row::new("wide", "0123456789ABCDEF 中文", false)];
        state.draw();
        let width = visible_width(&drain(&buf).replace("\x1b[2K", "").replace("\r\n", ""));
        assert_eq!(width, 9, "kept one column free of the width");
        assert!(state.drawn[0].starts_with("012345678"));
    }

    /// A steady-state repaint overwrites the live rows in place instead of
    /// erasing the block first: no frame ever shows the line blanked.
    #[test]
    fn refresh_overwrites_the_live_rows_in_place() {
        let (mut state, buf) = test_state(40);
        state.rows = vec![Row::new("a", "alpha", false)];
        state.draw();
        drain(&buf);
        state.rows.push(Row::new("b", "beta", false));
        state.refresh();
        assert_eq!(
            drain(&buf),
            "\x1b[?2026h\x1b[1A\ralpha\x1b[K\r\nbeta\x1b[K\r\n\x1b[?2026l"
        );
    }

    /// The erase and the redrawn rows leave in one synchronized update, so the
    /// terminal never paints a frame with the block erased but not yet redrawn
    /// (that half-frame is the visible flicker).
    #[test]
    fn a_refresh_is_one_synchronized_flush() {
        let (mut state, buf) = test_state(40);
        state.rows = vec![Row::new("a", "alpha", false)];
        state.draw();
        drain(&buf);
        let before = flush_count(&buf);
        state.refresh();
        assert_eq!(
            drain(&buf),
            "\x1b[?2026h\x1b[1A\ralpha\x1b[K\r\n\x1b[?2026l"
        );
        assert_eq!(flush_count(&buf) - before, 1, "one flush per frame");
    }

    /// A width change can make the old rows wrap into more lines than they were
    /// drawn in, so that frame erases the block (at the new width) before
    /// redrawing instead of overwriting.
    #[test]
    fn a_resize_erases_the_block_before_redrawing() {
        let (mut state, buf) = test_state(20);
        state.rows = vec![Row::new(
            "a",
            "0123456789012345678901234567890123456789",
            false,
        )];
        state.draw();
        drain(&buf);
        state.width_override = Some(10);
        state.refresh();
        let out = drain(&buf);
        assert!(
            out.starts_with("\x1b[?2026h\x1b[2A\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1A\r"),
            "{out}"
        );
        assert!(!out.contains("\x1b[0J"), "no full-display erase: {out}");
        assert!(out.contains("\x1b[2K012345678\r\n"), "{out}");
    }

    /// After the terminal narrows, the previous rows occupy more physical
    /// lines; the block height must be recomputed at the *new* width or the
    /// erase lands on the wrong row and duplicates the block.
    #[test]
    fn block_height_is_recomputed_at_the_new_width() {
        let (mut state, _buf) = test_state(40);
        state.rows = vec![Row::new(
            "a",
            "0123456789012345678901234567890123456789",
            false,
        )];
        state.draw();
        assert_eq!(state.block_height(40), 1);
        assert_eq!(state.block_height(20), 2);
        assert_eq!(state.block_height(10), 4);
    }

    /// Closing a row scrolls its line into the transcript above the remaining
    /// live rows.
    #[test]
    fn a_closed_row_is_printed_above_the_live_rows() {
        let (mut state, buf) = test_state(40);
        state.rows = vec![Row::new("a", "alpha", false), Row::new("b", "beta", false)];
        state.draw();
        drain(&buf);
        state.remove_row("a");
        state.print_above("\u{2713} alpha");
        assert_eq!(
            drain(&buf),
            "\x1b[?2026h\x1b[2A\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1A\r\u{2713} alpha\r\n\x1b[2Kbeta\r\n\x1b[?2026l"
        );
    }

    /// Control characters in a backend error cannot split one row into two.
    #[test]
    fn messages_are_flattened_to_a_single_line() {
        assert_eq!(one_line("a\nb\rc\td"), "a b c d");
        assert_eq!(one_line("\x1b[32mok\x1b[0m"), "\x1b[32mok\x1b[0m");
    }

    // ── pipelined block (download row + commit progress row) ───────────────

    /// A bar over a test sink, so the row arithmetic can be asserted without a
    /// terminal.
    fn test_bar(width: u16) -> (DownloadBar, SharedBuf) {
        let (state, buf) = test_state(width);
        (
            DownloadBar {
                state,
                active: false,
                pkgs: Vec::new(),
                done: HashMap::new(),
                verify_total: 0,
                verify_done: 0,
                verify: HashMap::new(),
                script: Vec::new(),
            },
            buf,
        )
    }

    /// Start a bar with one package still transferring, including the blank
    /// spacer row that always precedes the download bar.
    fn transferring_bar(width: u16) -> (DownloadBar, SharedBuf) {
        let (mut bar, buf) = test_bar(width);
        bar.pkgs = vec![("main/git".to_owned(), 100)];
        bar.done.insert("main/git".to_owned(), 40);
        bar.active = true;
        let text = bar.line();
        bar.show_download_row(text);
        drain(&buf);
        (bar, buf)
    }

    /// The download bar is always preceded by a blank row, so it is separated
    /// from the transcript above it even without an extraction counter.
    #[test]
    fn the_download_row_is_preceded_by_a_blank_spacer() {
        let (mut bar, buf) = test_bar(40);
        bar.pkgs = vec![("main/git".to_owned(), 100)];
        bar.done.insert("main/git".to_owned(), 40);
        bar.active = true;
        let text = bar.line();
        bar.show_download_row(text);
        let out = drain(&buf);
        assert!(
            out.starts_with("\x1b[?2026h\x1b[2K\r\n\x1b[2K"),
            "a blank row is drawn before the download line: {out}"
        );
        let ids: Vec<&str> = bar.state.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["download-gap", "download"]);
    }

    /// Install-while-downloading draws the extracting counter above the
    /// download row's blank spacer.
    #[test]
    fn the_commit_counter_is_a_row_above_the_download_row_with_a_spacer() {
        let (mut bar, buf) = transferring_bar(40);
        bar.progress("  extracting 3/7");
        let ids: Vec<&str> = bar.state.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["progress", "download-gap", "download"]);
        assert_eq!(bar.state.rows[1].text, "", "the spacer row is blank");
        let out = drain(&buf);
        let progress = out.find("extracting 3/7").expect("progress row drawn");
        let download = out.find("100 B").expect("download row stays");
        assert!(progress < download, "progress above download: {out}");
        assert!(
            out.contains("extracting 3/7\x1b[K\r\n\x1b[K\r\n"),
            "a blank row sits between the bars: {out}"
        );
    }

    /// A permanent line (commit header, closure, script output) is drawn above
    /// all live rows, which are repainted afterwards.
    #[test]
    fn a_permanent_line_is_drawn_above_both_rows() {
        let (mut bar, buf) = transferring_bar(40);
        bar.progress("  extracting 3/7");
        drain(&buf);
        bar.note("\u{2713} git");
        let out = drain(&buf);
        let above = out.find("\u{2713} git").expect("line drawn");
        assert!(
            out.starts_with("\x1b[?2026h\x1b[3A\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[2A\r"),
            "erases the three-row block first: {out}"
        );
        assert!(
            out[above..].contains("extracting 3/7"),
            "all rows are repainted: {out}"
        );
    }

    /// A download progress update rewrites only its own row: the commit's
    /// extracting/spacer rows above are not touched.
    #[test]
    fn a_download_update_repaints_only_the_download_row() {
        let (mut bar, buf) = transferring_bar(120);
        bar.progress("  extracting 3/7");
        drain(&buf);
        let before = flush_count(&buf);

        bar.update("main/git", 50);
        let out = drain(&buf);
        assert!(out.starts_with("\x1b[?2026h\x1b[1A\r"), "{out}");
        assert!(out.contains("50%"), "new download text: {out}");
        assert!(!out.contains("extracting"), "install row untouched: {out}");
        assert!(
            out.ends_with("\x1b[1B\x1b[?2026l"),
            "cursor back below: {out}"
        );
        assert_eq!(flush_count(&buf) - before, 1, "one frame, one flush");
    }

    /// The commit's transient row update is likewise confined to that row.
    #[test]
    fn a_commit_update_repaints_only_the_progress_row() {
        let (mut bar, buf) = transferring_bar(120);
        bar.progress("  extracting 3/7");
        drain(&buf);

        bar.progress("  extracting 4/7");
        let out = drain(&buf);
        assert!(out.starts_with("\x1b[?2026h\x1b[3A\r"), "{out}");
        assert!(out.contains("extracting 4/7"), "new counter: {out}");
        assert!(!out.contains("100 B"), "download row untouched: {out}");
        assert!(
            out.ends_with("\x1b[3B\x1b[?2026l"),
            "cursor back below: {out}"
        );
    }

    /// Settling the extraction counter turns it into a permanent line in the
    /// same frame: the detail stays above the download row instead of jumping
    /// over it, and the spacer row disappears with the transient row.
    #[test]
    fn progress_settle_promotes_above_the_download_row_in_one_frame() {
        let (mut bar, buf) = transferring_bar(40);
        bar.progress("  extracting 3/7");
        drain(&buf);
        let before = flush_count(&buf);

        assert!(bar.progress_settle("  extracting 3/7 done"));
        let out = drain(&buf);
        let line = out.find("extracting 3/7 done").expect("permanent line");
        let download = out.find("100 B").expect("download row");
        assert!(line < download, "settled line sits above download: {out}");
        assert!(
            out.starts_with("\x1b[?2026h\x1b[3A\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[2A\r"),
            "one erase of the old three-row block: {out}"
        );
        let ids: Vec<&str> = bar.state.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["download-gap", "download"],
            "progress row is gone; download keeps its spacer"
        );
        assert!(
            out.contains("extracting 3/7 done\r\n\x1b[2K\r\n\x1b[2K"),
            "settled line stays above the spacer and download row: {out}"
        );
        assert_eq!(flush_count(&buf) - before, 1, "one frame, one flush");
    }

    /// Re-setting a row to the text it already shows writes nothing.
    #[test]
    fn an_unchanged_row_update_is_a_no_op() {
        let (mut bar, buf) = transferring_bar(40);
        drain(&buf);
        let before = flush_count(&buf);

        bar.update("main/git", 40);
        assert_eq!(drain(&buf), "", "no bytes for an unchanged row");
        assert_eq!(flush_count(&buf), before, "no flush either");
    }

    /// Ending the extracting counter drops only its row; the download row keeps
    /// running.
    #[test]
    fn progress_end_keeps_the_download_row() {
        let (mut bar, buf) = transferring_bar(40);
        bar.progress("  extracting 3/7");
        drain(&buf);
        bar.progress_end();
        let ids: Vec<&str> = bar.state.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["download-gap", "download"]);
        let out = drain(&buf);
        assert!(out.contains("100 B"), "{out}");
        assert!(!out.contains("extracting"), "{out}");
    }

    /// The transfer row leaving the screen must not take a commit's live
    /// progress row with it.
    #[test]
    fn finish_keeps_a_live_progress_row() {
        let (mut bar, buf) = transferring_bar(40);
        bar.progress("  extracting 3/7");
        drain(&buf);
        bar.finish();
        assert!(!bar.is_active());
        assert_eq!(bar.state.rows.len(), 1);
        assert_eq!(bar.state.rows[0].id, "progress");
        let out = drain(&buf);
        assert!(out.contains("extracting"), "{out}");
        assert!(!out.contains("100 B"), "the download row left: {out}");
    }

    /// With nothing drawn the block takes no permanent lines, so a redirected
    /// run (or a phase that draws nothing) keeps its own stream.
    #[test]
    fn a_block_without_rows_takes_no_permanent_lines() {
        let (bar, _buf) = test_bar(40);
        assert!(!Mutex::new(bar).line("plain line"));

        let (mut bar, _buf) = test_bar(40);
        bar.progress("  extracting 1/2");
        assert_eq!(bar.state.rows.len(), 1, "no spacer without a download row");
        assert_eq!(bar.state.rows[0].id, "progress");
        assert!(Mutex::new(bar).line("line above the counter"));
    }

    /// A chatty manifest script is buffered as permanent transcript and only
    /// drawn when flushed, never riding or tearing the live block.
    #[test]
    fn script_output_is_buffered_then_flushed_above_the_block() {
        let (mut bar, buf) = transferring_bar(40);
        bar.script("  Try applying crack patch...");
        bar.script("  True");
        assert_eq!(
            drain(&buf),
            "",
            "script lines wait for the batch flush, not a per-line repaint"
        );
        assert_eq!(bar.state.rows.len(), 2, "download spacer + download row");
        assert_eq!(bar.script.len(), 2, "both lines held for the transcript");

        assert!(
            bar.flush_script().is_none(),
            "a live block takes the lines above it"
        );
        let out = drain(&buf);
        assert!(
            out.starts_with("\x1b[?2026h\x1b[2A\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1A\r"),
            "one erase of the two-row block: {out}"
        );
        assert!(out.contains("Try applying crack patch"), "{out}");
        assert!(out.contains("True"), "{out}");
        assert!(out.contains("100 B"), "download row redrawn: {out}");
        assert_eq!(bar.state.rows.len(), 2);
        assert!(bar.script.is_empty(), "the buffer is drained");
    }

    /// With no live rows the transcript is handed back to the caller so the
    /// normal output path can print it on stdout.
    #[test]
    fn script_flush_without_a_live_block_returns_the_lines() {
        let (mut bar, buf) = test_bar(40);
        bar.script("line one");
        bar.script("line two");
        let lines = bar.flush_script().expect("handed back");
        assert_eq!(lines, vec!["line one".to_owned(), "line two".to_owned()]);
        assert_eq!(drain(&buf), "", "nothing drawn by the bar");
        assert!(bar.flush_script().is_none(), "buffer already drained");
    }

    /// At the commit boundary the held transcript is flushed above the block
    /// in one frame.
    #[test]
    fn script_transcript_is_flushed_above_the_block_in_one_frame() {
        let (mut bar, buf) = transferring_bar(40);
        bar.script("  Try applying crack patch...");
        bar.script("  [Portable Mode]: Migrating user config data . . .");
        drain(&buf);

        bar.flush_script();
        let out = drain(&buf);
        assert!(
            out.starts_with("\x1b[?2026h\x1b[2A\r\x1b[2K\x1b[1B\r\x1b[2K\x1b[1A\r"),
            "one erase of the block: {out}"
        );
        let first = out.find("Try applying crack patch").expect("first line");
        let second = out
            .find("[Portable Mode]: Migrating user config data")
            .expect("second line");
        let download = out.find("100 B").expect("download row");
        assert!(first < second, "transcript keeps its order: {out}");
        assert!(
            second < download,
            "transcript lands above the download row: {out}"
        );
        assert_eq!(
            bar.state.rows.len(),
            2,
            "download spacer and download row remain"
        );
        assert!(bar.script.is_empty(), "the buffer is drained");
    }
}
