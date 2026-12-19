//! Unified CLI output — a single renderer with one constant style.
//!
//! Pretty stdout output is deliberately minimal and constant across all
//! commands. Detailed, granular debugging is routed to the tracing log
//! channel instead (driven by -v / -vv / -vvv), so stdout never grows a
//! second, noisier path. There is no scoop/pacman dual style.
//!
//! # Color palette
//!
//! Every colour in the CLI resolves through one role in [`style`]; no command
//! picks its own ANSI colour. The roles use only the normal-intensity ANSI set
//! (36/32/33/31/90) plus bold-on-default-foreground for emphasis, so the same
//! output stays legible on both dark and light terminal themes.
//!
//! | Role     | ANSI                     | Used for                             |
//! |----------|--------------------------|--------------------------------------|
//! | accent   | dark cyan (36)           | `::` headers, table headers, labels, arrows, bar |
//! | emphasis | bold, default foreground | package / entity names               |
//! | success  | dark green (32)          | `ok`, `✓`, versions                  |
//! | warning  | dark yellow (33)         | `WARN` prefix, warnings              |
//! | danger   | dark red (31)            | `ERROR` prefix, `✗`, failures        |
//! | dim      | dark grey (90)           | counters (k/N), notes, steps, rules  |
//!
//! Why not the obvious names: crossterm's `white`/`grey` are ANSI 97/37 and its
//! `red`/`green`/`yellow`/`cyan`/`blue` are the *bright* 91/92/93/96/94 — all of
//! which wash out on a light terminal theme — while ANSI 34 (`dark_blue`) is
//! too dark on a dark theme. The roles above avoid both failure modes.
//!
//! Color can be disabled via --no-color, NO_COLOR, or config. The roles gate on
//! that flag themselves and return plain text when it is off, so no stray SGR
//! escape (not even bold) reaches piped output.
//!
//! # Primitives
//!
//! - header: section heading.
//! - commit_header: per-package commit header (k/N) pkg [: old -> new].
//! - action: per-package counting line (k/N) verb pkg.
//! - closure_done / closure_fail: per-package success/failure closure.
//! - done / ok: success markers.
//! - info / warn / err: side notes and prefixes.
//! - result_line / result_message_line: bucket-scan report lines
//!   (`SYM name  detail` / `SYM name: message`, from [`ResultMark`]).
//! - field / named: structured label/value lines.
//!
//! # Live rows
//!
//! The sync event loop draws its download/commit rows through a
//! [`LiveScreen`]. While rows are on screen every permanent line is routed
//! *above* them instead of colliding with them. The routing lives here rather
//! than in [`crate::cui`] because it must also cover the synchronous
//! [`Output`](libscoop::output::Output) sink: install code calls
//! `session.output()`, which would otherwise print straight to stdout in the
//! middle of the live block.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

static COLOR_ENABLED: AtomicBool = AtomicBool::new(true);
static SHOW_STEPS: AtomicBool = AtomicBool::new(false);
static SHOW_DETAILS: AtomicBool = AtomicBool::new(false);

/// A live block of rows that permanent output must not overwrite.
///
/// The sync event loop draws the aggregate download row, plus (in the
/// pipelined install mode) the extracting counter of the package being
/// committed, and installs that block here. While rows are on screen every
/// permanent line the CLI prints goes through [`line`](LiveScreen::line)
/// instead of straight to stdout/stderr, so a commit transcript lands *above*
/// the download row it belongs to while the transfers keep updating below it.
///
/// Each method reports whether it took the text: `false` means nothing is
/// drawn, and the caller falls back to its own stream. That is what keeps a
/// redirected run (no terminal, no rows) byte-identical to the old output.
pub trait LiveScreen: Send + Sync {
    /// Draw one permanent line above the live rows.
    fn line(&self, text: &str) -> bool;
    /// Replace the transient progress row (an in-place counter).
    fn progress(&self, text: &str) -> bool;
    /// Drop the transient progress row.
    fn progress_end(&self) -> bool;
    /// Replace the transient progress row with a permanent line above the
    /// remaining live rows in one frame.
    fn progress_settle(&self, text: &str) -> bool;
}

/// The live block installed by the sync event loop, if any.
///
/// Process-wide like the verbosity flags: one command runs at a time, and the
/// event loop owns the block for exactly its own lifetime.
static LIVE_SCREEN: Mutex<Option<Arc<dyn LiveScreen>>> = Mutex::new(None);

/// Install (or clear) the [`LiveScreen`] that permanent output is routed to.
pub fn set_live_screen(screen: Option<Arc<dyn LiveScreen>>) {
    *LIVE_SCREEN.lock().unwrap_or_else(|e| e.into_inner()) = screen;
}

fn live_screen() -> Option<Arc<dyn LiveScreen>> {
    LIVE_SCREEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Whether a live block is installed for this run (an interactive terminal).
///
/// Lets a renderer decide whether to promote a transient row into a permanent
/// line above the block without changing redirected output.
pub fn has_live_screen() -> bool {
    live_screen().is_some()
}

/// The routing decision itself, split out so it is testable without the
/// process-wide screen.
fn route(screen: Option<&dyn LiveScreen>, text: &str) -> bool {
    screen.is_some_and(|screen| screen.line(text))
}

/// Route one permanent line: the live block if it took it, `stdout` otherwise.
fn emit(text: impl AsRef<str>) {
    if route(live_screen().as_deref(), text.as_ref()) {
        return;
    }
    println!("{}", text.as_ref());
}

/// The `stderr` counterpart of [`emit`].
fn emit_err(text: impl AsRef<str>) {
    if route(live_screen().as_deref(), text.as_ref()) {
        return;
    }
    eprintln!("{}", text.as_ref());
}

/// Print one already-formatted permanent line (no styling, no indent).
///
/// The escape hatch for a caller that composes its own line (the event
/// handler's PowerShell script output) but still has to respect the live
/// block above it.
pub fn line(text: impl AsRef<str>) {
    emit(text);
}

/// The `stderr` counterpart of [`line`].
pub fn line_err(text: impl AsRef<str>) {
    emit_err(text);
}

/// Enable or disable colored output.
pub fn set_color_enabled(enabled: bool) {
    COLOR_ENABLED.store(enabled, Ordering::Relaxed);
    // crossterm respects NO_COLOR env var by default; force the override
    crossterm::style::force_color_output(enabled);
}

/// Whether verbose step output is enabled (the global `-v` flag and above).
pub fn show_steps() -> bool {
    SHOW_STEPS.load(Ordering::Relaxed)
}

/// Turn verbose step output on/off (mirrors [`set_color_enabled`]; set once at
/// startup from the global verbosity level).
pub fn set_show_steps(enabled: bool) {
    SHOW_STEPS.store(enabled, Ordering::Relaxed);
}

/// Whether high-verbosity detail lines are enabled (the global `-vv` and above).
///
/// A step ([`step`]) names *what* an operation is doing; a detail ([`detail`])
/// spells out the data behind a message (which processes hold an app back).
/// The second is one notch more granular, so it needs `-vv`.
pub fn show_details() -> bool {
    SHOW_DETAILS.load(Ordering::Relaxed)
}

/// Turn high-verbosity detail lines on/off (set once at startup from the
/// global verbosity level, next to [`set_show_steps`]).
pub fn set_show_details(enabled: bool) {
    SHOW_DETAILS.store(enabled, Ordering::Relaxed);
}

/// Whether colored output is enabled (see [`set_color_enabled`]).
pub fn color_enabled() -> bool {
    COLOR_ENABLED.load(Ordering::Relaxed)
}

/// The single output palette: one role per semantic element.
///
/// Every command colours text through these functions instead of calling
/// crossterm's `Stylize` directly, so the whole CLI shares one scheme and no
/// command can introduce a theme-dependent colour. Each role is a no-op when
/// colour output is disabled, returning the plain text.
pub mod style {
    use crossterm::style::{Attribute, Color, Stylize};

    /// Paint `msg` with an optional foreground colour and/or bold, or return
    /// it unchanged when colour output is off.
    fn paint(msg: &str, color: Option<Color>, bold: bool) -> String {
        if !super::color_enabled() {
            return msg.to_owned();
        }
        let mut styled = msg.stylize();
        if let Some(color) = color {
            styled = styled.with(color);
        }
        if bold {
            styled = styled.attribute(Attribute::Bold);
        }
        styled.to_string()
    }

    /// Accent: `::` section headers, field labels, arrows, progress-bar fill.
    pub fn accent(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkCyan), false)
    }

    /// Accent, bold: `::` section headers, table header rows and field labels.
    ///
    /// Table headers use this rather than [`emphasis`]: on terminals that render
    /// bold-on-default as plain text, a header row of only-bold cells is
    /// indistinguishable from the data below it, while the accent colour reads
    /// as a header on both light and dark themes.
    pub fn accent_bold(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkCyan), true)
    }

    /// Emphasis: package / entity names. Bold on the default foreground, so it
    /// reads as black-on-light and white-on-dark. Not for header rows (see
    /// [`accent_bold`]).
    pub fn emphasis(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), None, true)
    }

    /// Success: `ok`, `✓`, a new version.
    pub fn success(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkGreen), false)
    }

    /// Warning text.
    pub fn warning(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkYellow), false)
    }

    /// Warning, bold: the `WARN` prefix.
    pub fn warning_bold(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkYellow), true)
    }

    /// Failure text.
    pub fn danger(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkRed), false)
    }

    /// Failure, bold: the `ERROR` prefix and the `✗` cross.
    pub fn danger_bold(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkRed), true)
    }

    /// Dim: counters (`k/N`), notes, steps, table rules, dimmed rows.
    pub fn dim(msg: impl AsRef<str>) -> String {
        paint(msg.as_ref(), Some(Color::DarkGrey), false)
    }
}

/// Render a verbose "verb + object" lifecycle step line (the `-v` expansion).
///
/// `sentence` is the fully localized phrase (the `object` already substituted,
/// e.g. `Running pre_install script` or `解压 7zip-24.09.7z`). The parts before
/// and after the `object` are grey (notes colour) so the line reads as
/// subordinate detail under the package commit header; the `object` itself is
/// emitted in the default foreground so the concrete target stands out. When
/// `object` is absent (phrase-only lines) the whole sentence is grey.
///
/// These lines only appear when verbose step output is enabled; at the default
/// verbosity nothing is printed here.
pub fn step(sentence: impl AsRef<str>, object: Option<impl AsRef<str>>) {
    if !show_steps() {
        return;
    }
    let sentence = sentence.as_ref();
    match object {
        Some(o) => {
            let o = o.as_ref();
            if let Some(i) = sentence.find(o)
                && !o.is_empty()
            {
                emit(format!(
                    "  {}{}{}",
                    style::dim(&sentence[..i]),
                    o,
                    style::dim(&sentence[i + o.len()..])
                ));
            } else {
                emit(format!("  {}", style::dim(sentence)));
            }
        }
        None => emit(format!("  {}", style::dim(sentence))),
    }
}

/// Render a high-verbosity detail line: `  {dim text}`, on **stderr**.
///
/// Detail is the data behind a message — the running processes that hold an
/// app back, for instance. It belongs *under* the message it explains, and
/// that message is a warning on stderr ([`warn`]), so the detail goes there
/// too: a redirected run must never split a warning from its own explanation.
/// Printed only at `-vv` and above; at `-v` and below nothing is emitted.
pub fn detail(msg: impl AsRef<str>) {
    if !show_details() {
        return;
    }
    emit_err(format!("  {}", style::dim(msg.as_ref())));
}

/// Section heading: `:: resolving...` (accent bold).
pub fn header(msg: impl AsRef<str>) {
    emit(format!(
        "\n{} {}",
        style::accent_bold("::"),
        style::accent_bold(msg.as_ref())
    ));
}

/// Informational side note (dim).
pub fn info(msg: impl AsRef<str>) {
    emit(style::dim(msg.as_ref()));
}

/// Post-install notes, framed the way upstream `show_notes` does
/// (lib/install.ps1:355-362): the `Notes` heading, a `-----` rule, the notes
/// themselves, and a closing rule.
///
/// The notes arrive already expanded (`$dir`, `$persist_dir`, …) from the
/// install pipeline; this only frames and colours them. Upstream prints the
/// notes through `Write-Output`, so they belong on **stdout**, and the whole
/// block is subordinate detail — hence dim, like [`info`].
pub fn notes(notes: impl AsRef<str>) {
    for line in [
        // Reuses the `info` view's label: upstream has exactly one word for
        // this heading, so a second key would only be a copy that drifts.
        hok_i18n::t!("cmd.info_notes"),
        "-----".to_string(),
        notes.as_ref().to_string(),
        "-----".to_string(),
    ] {
        info(line);
    }
}

/// A package suggestion line ("'x' suggests installing 'y'."), in
/// upstream's **DarkYellow** (`lib/install.ps1:421`), on stdout.
///
/// Deliberately not [`warn`]: a suggestion is not a warning, carries no
/// `WARN` prefix, and must not move to stderr (upstream writes it with
/// `Write-Host`, and hok's stdout carries the install transcript).
pub fn suggest(msg: impl AsRef<str>) {
    emit(style::warning(msg.as_ref()));
}

/// Informational side note on **stderr** (dim).
///
/// For a note addressed to the human that must not join the command's stdout:
/// `hok config -j` prints one JSON document there, and a path line before it
/// would break every consumer that parses that document.
pub fn note(msg: impl AsRef<str>) {
    emit_err(style::dim(msg.as_ref()));
}

/// Warning message (yellow bold prefix, to stderr).
pub fn warn(msg: impl AsRef<str>) {
    emit_err(format!(
        "{} {m}",
        style::warning_bold("WARN"),
        m = msg.as_ref()
    ));
}

/// Error message (red bold prefix, to stderr).
pub fn err(msg: impl AsRef<str>) {
    emit_err(format!(
        "{} {m}",
        style::danger_bold("ERROR"),
        m = msg.as_ref()
    ));
}

/// Which PowerShell stream a script output line belongs to (drives its colour).
#[derive(Clone, Copy)]
pub enum ScriptStream {
    /// Success / information stream — shown in the default foreground.
    Info,
    /// Warning stream — shown in yellow.
    Warning,
    /// Error stream / stderr — shown in red.
    Error,
}

/// Colour a single script output line by the stream it came from, for the
/// `  {line}` rendering the frontend uses for package scripts.
///
/// A line that already carries script-embedded ANSI (contains `ESC`) is passed
/// through untouched so we never double-wrap and corrupt the script's own
/// colours; only lines without their own colour get the conventional colour
/// for their stream (error red / warning yellow / stdout stays default).
pub fn script_line(stream: ScriptStream, text: impl AsRef<str>) -> String {
    let text = text.as_ref();
    if text.contains('\x1b') {
        text.to_string()
    } else {
        match stream {
            ScriptStream::Info => text.to_string(),
            ScriptStream::Warning => style::warning(text),
            ScriptStream::Error => style::danger(text),
        }
    }
}

/// Status/note line (dim), with a trailing ellipsis for live progress feel.
pub fn status(msg: impl AsRef<str>) {
    emit(status_line(msg));
}

/// The dim "  {msg}..." status line as a styled string, without printing.
///
/// Lets a component (e.g. the download bar `note`) render a status
/// line through its own sink while staying visually identical to [`status`].
///
/// The ellipsis is appended only when the localized phrase does not already end
/// in one (`.` / `。`): phrases own their own punctuation, so `Resolving
/// packages...` must not become `Resolving packages......`. Sentences that
/// already terminate (e.g. `Loading x from cache.`) are printed as-is.
pub fn status_line(msg: impl AsRef<str>) -> String {
    let msg = msg.as_ref();
    let ellipsis = if msg.ends_with('.') || msg.ends_with('。') {
        ""
    } else {
        "..."
    };
    format!("  {}{ellipsis}", style::dim(msg))
}

/// Rewrite the current terminal line in place with a dim status phrase.
///
/// The progress counterpart of [`status`] for counters that tick many times a
/// second (extraction n/total, `7z NN%`): it clears the line with `\r\x1b[2K`
/// and redraws it so a shorter phrase leaves no tail behind. Styled exactly like
/// [`status`] so a live progress row reads as one of the verb-status lines, and
/// it never adds a trailing newline — the emitting stage terminates the row.
pub fn status_in_place(msg: impl AsRef<str>) {
    let text = format!("  {}", style::dim(msg.as_ref()));
    if live_screen().is_some_and(|screen| screen.progress(&text)) {
        return;
    }
    print!("{}", status_in_place_line(msg));
    let _ = std::io::stdout().flush();
}

/// End an in-place progress row.
///
/// On a terminal the counter is a live row above the download row (which is
/// always preceded by its own blank spacer row), so ending it is dropping the
/// counter row while the download bar stays put; off a terminal the row is a
/// `\r`-prefixed line that never carries a newline, so it is terminated here.
pub fn in_place_end() {
    if live_screen().is_some_and(|screen| screen.progress_end()) {
        return;
    }
    println!();
}

/// Settle a transient progress row into a permanent dim line.
///
/// On a terminal the live block promotes the row above the remaining rows in
/// one frame; without a transient row (but still with a live screen) the line
/// is emitted as normal permanent output. Off a terminal it only closes the
/// in-place row, matching [`in_place_end`].
pub fn progress_settle(text: impl AsRef<str>) {
    let text = text.as_ref();
    if live_screen().is_some_and(|screen| screen.progress_settle(text)) {
        return;
    }
    if has_live_screen() {
        emit(text);
        return;
    }
    println!();
}

/// The `\r\x1b[2K  {dim msg}` in-place status row as a styled string, without
/// printing (the testable half of [`status_in_place`]).
pub fn status_in_place_line(msg: impl AsRef<str>) -> String {
    format!("\r\x1b[2K  {}", style::dim(msg.as_ref()))
}
/// Label-value pair (label accent bold).
pub fn field(label: impl AsRef<str>, value: impl AsRef<str>) {
    emit(format!(
        "  {} {}",
        style::accent_bold(label.as_ref()),
        value.as_ref()
    ));
}

/// Operation completed with a success marker: check msg (green).
pub fn done(msg: impl AsRef<str>) {
    emit(done_line(msg));
}

/// The `  ✓ {msg}` completion line as a styled string, without printing.
///
/// The testable, re-routable half of [`done`]: a caller drawing its own live
/// progress row (checkver's spinner) must emit the line *through* that row
/// instead of straight to stdout, or the two fight over the terminal.
pub fn done_line(msg: impl AsRef<str>) -> String {
    format!("  {} {}", style::success("✓"), style::success(msg.as_ref()))
}

/// Per-package commit header: `(k/N) name` with an optional `: old -> new`
/// version change.
///
/// The counting counter (dim) anchors the package in the commit sequence; the
/// name is emphasized (bold default foreground); versions are success green;
/// the arrow is accent. When `old` and `new` are both empty (e.g. uninstall,
/// which has no version change) it renders just `(k/N) name`.
pub fn commit_header(
    index: usize,
    total: usize,
    pkg: impl AsRef<str>,
    old: impl AsRef<str>,
    new: impl AsRef<str>,
) {
    let counter = style::dim(format!("({index}/{total})"));
    let name = style::emphasis(pkg.as_ref());
    if new.as_ref().is_empty() {
        emit(format!("{counter} {name}"));
    } else if old.as_ref().is_empty() {
        // Fresh install: `(k/N) name: new`.
        emit(format!(
            "{counter} {name}: {}",
            style::success(new.as_ref())
        ));
    } else {
        // Upgrade: `(k/N) name: old -> new`.
        emit(format!(
            "{counter} {name}: {} {} {}",
            style::success(old.as_ref()),
            style::accent("->"),
            style::success(new.as_ref())
        ));
    }
}

/// Per-package success closure: `  ✓ pkg` (success check + emphasized name).
///
/// The bare closure of the commit phase — the counter lives on the header
/// rendered by [`commit_header`], so this line stays `✓ pkg` for grep-able
/// pipe output.
pub fn closure_done(pkg: impl AsRef<str>) {
    emit(format!(
        "{} {}",
        style::success("✓"),
        style::emphasis(pkg.as_ref())
    ));
}

/// Per-package failure closure: `  ✗ pkg (err)`.
///
/// Like [`closure_done`] but with a bold red cross and the error message in
/// red — the failure counterpart of the per-package commit closure.
pub fn closure_fail(pkg: impl AsRef<str>, err: impl AsRef<str>) {
    emit(format!(
        "{} {} ({})",
        style::danger_bold("✗"),
        style::emphasis(pkg.as_ref()),
        style::danger(err.as_ref())
    ));
}

/// The outcome a report line states — one symbol and one [`style`] role each.
///
/// Shared by the bucket-scanning report commands (`checkver` first, its
/// siblings later) so the symbol set cannot drift command by command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultMark {
    /// A newer version exists: `↑`.
    Updated,
    /// The upstream version went backwards: `↓`.
    Downgrade,
    /// Up to date / passed: `✓`.
    Ok,
    /// Failed: `✗`.
    Failed,
    /// Warning: `!`.
    Warn,
}

impl ResultMark {
    /// The symbol this mark prints in column 1, bold and coloured.
    fn symbol(self) -> String {
        match self {
            ResultMark::Updated => style::accent_bold("↑"),
            ResultMark::Downgrade => style::warning_bold("↓"),
            ResultMark::Ok => style::success("✓"),
            ResultMark::Failed => style::danger_bold("✗"),
            ResultMark::Warn => style::warning_bold("!"),
        }
    }

    /// The role a diagnostic message takes under this mark.
    fn message(self, msg: &str) -> String {
        match self {
            ResultMark::Failed => style::danger(msg),
            ResultMark::Warn => style::warning(msg),
            _ => style::success(msg),
        }
    }
}

/// One measurement result, as a styled string: `SYM name  detail`.
///
/// `detail` is a noun phrase the caller composes — a version delta, a count, a
/// path — and it keeps whatever colouring the caller gave it, so a delta can be
/// dim/green/green instead of one flat colour. Everything else (the symbol, the
/// name's emphasis, the two-space column) belongs to this module, which is what
/// keeps the marks from drifting per command.
///
/// Returned rather than printed because a caller with a live progress row has
/// to route the line through that row's own sink.
pub fn result_line(mark: ResultMark, name: impl AsRef<str>, detail: impl AsRef<str>) -> String {
    let detail = detail.as_ref();
    if detail.is_empty() {
        format!("{} {}", mark.symbol(), style::emphasis(name.as_ref()))
    } else {
        format!(
            "{} {}  {detail}",
            mark.symbol(),
            style::emphasis(name.as_ref())
        )
    }
}

/// One diagnostic result, as a styled string: `SYM name: message`.
///
/// The sentence-shaped counterpart of [`result_line`]; `message` takes the
/// colour of `mark`.
pub fn result_message_line(
    mark: ResultMark,
    name: impl AsRef<str>,
    message: impl AsRef<str>,
) -> String {
    format!(
        "{} {}: {}",
        mark.symbol(),
        style::emphasis(name.as_ref()),
        mark.message(message.as_ref())
    )
}

/// Print "ok".
pub fn ok() {
    emit(format!("  {}", style::success(hok_i18n::t!("output.ok"))));
}

/// Named entity + message (name emphasized).
pub fn named(name: impl AsRef<str>, msg: impl AsRef<str>) {
    emit(format!(
        "  {} {}",
        style::emphasis(name.as_ref()),
        msg.as_ref()
    ));
}

/// Per-package counting action line: `(k/N) verb pkg`.
///
/// The counter is dim; the package name is emphasized so each line answers
/// "which package + what action + result" in one readable row.
#[allow(dead_code)] // reserved for the per-package counting rows (phases ②③)
pub fn action(k: usize, n: usize, verb: impl AsRef<str>, pkg: impl AsRef<str>) {
    emit(format!(
        "{} {} {}",
        style::dim(format!("({k}/{n})")),
        verb.as_ref(),
        style::emphasis(pkg.as_ref())
    ));
}

/// Prompt user to continue or not.
pub fn prompt_yes_no() -> bool {
    loop {
        print!("\n{} ", hok_i18n::t!("output.confirm_continue"));
        std::io::stdout().flush().unwrap();
        let mut input = String::new();
        // EOF (piped/no input) or a read error must not spin forever — a
        // non-interactive confirmation is conservatively "no".
        match std::io::stdin().read_line(&mut input) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(_) => return false,
        }
        let c = input.trim_end();
        if c.chars().count() == 1 {
            let ch: char = c.chars().next().unwrap();
            if ['y', 'Y', 'n', 'N'].contains(&ch) {
                return ch == 'y' || ch == 'Y';
            }
        }
        if c.is_empty() {
            // An empty line is a "no".
            return false;
        }
    }
}

/// Display an interactive prompt message (no trailing newline).
pub fn prompt(msg: impl AsRef<str>) {
    print!("\n{} ", msg.as_ref());
    let _ = std::io::stdout().flush();
}

/// Read a 0-based selection index in `0..count` after the localized selection
/// prompt. Returns `None` on EOF / empty / non-numeric / out-of-range input so
/// the caller decides how to report an invalid choice (shared by the
/// "choose among multiple matches" flows of `cat` / `home` / `depends`).
pub fn prompt_select(count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    print!("\n{} ", hok_i18n::t!("output.select_prompt"));
    let _ = std::io::stdout().flush();
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err() {
        return None;
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let index = trimmed.parse::<usize>().ok()?;
    (index < count).then_some(index)
}
/// Inline progress with flush (paired with ok/err/done).
/// Example: progress("Holding", "7zip") → "  Holding 7zip... "
pub fn progress(action: impl AsRef<str>, target: impl AsRef<str>) {
    print!("  {} {}... ", action.as_ref(), target.as_ref());
    let _ = std::io::stdout().flush();
}

/// Print a phrase verbatim — no indent, no trailing newline — and flush.
///
/// For upstream's `Write-Host -NoNewline` announcements, which carry their own
/// spacing and are completed by a later line: `Checking repo... ` followed by
/// `OK` (`lib/buckets.ps1:149,163`).
pub fn inline(text: impl AsRef<str>) {
    print!("{}", text.as_ref());
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The palette reads a process-global flag, so colour tests serialize.
    static LOCK: Mutex<()> = Mutex::new(());

    /// Run `f` with colour forced on, restoring it afterwards.
    fn with_color<T>(f: impl FnOnce() -> T) -> T {
        set_color_enabled(true);
        let out = f();
        set_color_enabled(true);
        out
    }

    /// Run `f` with colour forced off, restoring it afterwards.
    fn without_color<T>(f: impl FnOnce() -> T) -> T {
        set_color_enabled(false);
        let out = f();
        set_color_enabled(true);
        out
    }

    /// The palette must stay on the normal-intensity ANSI set (36/32/33/31/90)
    /// plus bold-on-default: the bright variants (37/97/91/92/93/96/94) and
    /// ANSI 34 wash out on one terminal theme or the other.
    #[test]
    fn roles_use_theme_relative_colors() {
        let _guard = LOCK.lock().unwrap();
        with_color(|| {
            assert!(style::accent("x").contains("38;5;6m"), "accent = dark cyan");
            assert!(
                style::success("x").contains("38;5;2m"),
                "success = dark green"
            );
            assert!(
                style::warning("x").contains("38;5;3m"),
                "warning = dark yellow"
            );
            assert!(style::danger("x").contains("38;5;1m"), "danger = dark red");
            assert!(style::dim("x").contains("38;5;8m"), "dim = dark grey");

            // Emphasis is bold on the default foreground, never a white/grey fg.
            let emphasis = style::emphasis("x");
            assert!(emphasis.contains("\x1b[1m"), "emphasis = bold");
            assert!(!emphasis.contains("38;5;"), "emphasis keeps default fg");

            // No role may reach for a bright/theme-dependent colour.
            let all = [
                style::accent("x"),
                style::accent_bold("x"),
                style::emphasis("x"),
                style::success("x"),
                style::warning("x"),
                style::warning_bold("x"),
                style::danger("x"),
                style::danger_bold("x"),
                style::dim("x"),
            ];
            for forbidden in [
                "38;5;7m",  // grey (37)
                "38;5;15m", // white (97)
                "38;5;9m",  // bright red (91)
                "38;5;10m", // bright green (92)
                "38;5;11m", // bright yellow (93)
                "38;5;12m", // bright blue (94)
                "38;5;14m", // bright cyan (96)
                "38;5;4m",  // dark blue (34)
            ] {
                assert!(
                    all.iter().all(|s| !s.contains(forbidden)),
                    "palette must not emit {forbidden}"
                );
            }
        });
    }

    /// With colour off every role returns plain text — including bold, which
    /// crossterm's own `Stylize` would leak into piped output.
    #[test]
    fn roles_are_plain_without_color() {
        let _guard = LOCK.lock().unwrap();
        without_color(|| {
            for styled in [
                style::accent("pkg"),
                style::accent_bold("pkg"),
                style::emphasis("pkg"),
                style::success("pkg"),
                style::warning("pkg"),
                style::warning_bold("pkg"),
                style::danger("pkg"),
                style::danger_bold("pkg"),
                style::dim("pkg"),
            ] {
                assert_eq!(styled, "pkg");
            }
        });
    }

    /// A status phrase owns its own punctuation: the live-progress ellipsis is
    /// appended only when the phrase has none, so nothing renders as `......`.
    #[test]
    fn status_line_appends_at_most_one_ellipsis() {
        let _guard = LOCK.lock().unwrap();
        without_color(|| {
            assert_eq!(
                status_line("Resolving packages..."),
                "  Resolving packages..."
            );
            assert_eq!(status_line("Resolving packages"), "  Resolving packages...");
            assert_eq!(
                status_line("Loading x from cache."),
                "  Loading x from cache."
            );
            assert_eq!(
                status_line("无需下载，均已在缓存中。"),
                "  无需下载，均已在缓存中。"
            );
        });
    }

    /// The in-place progress row (extraction counters) is a dim status line like
    /// every other verb-status phrase, not default-foreground text.
    #[test]
    fn in_place_status_shares_the_status_colour() {
        let _guard = LOCK.lock().unwrap();
        with_color(|| {
            let line = status_in_place_line("extracting: x 1/2");
            assert!(line.starts_with("\r\x1b[2K  "), "clears the row first");
            assert!(line.contains(&style::dim("extracting: x 1/2")));
            assert!(line.contains("38;5;8m"), "dim = dark grey");
        });
        without_color(|| {
            assert_eq!(status_in_place_line("x"), "\r\x1b[2K  x");
        });
    }

    /// A result line is `SYM name  detail` (just `SYM name` with no detail), and
    /// `SYM name: message` for the sentence-shaped form.
    #[test]
    fn result_lines_use_one_mark_per_outcome() {
        let _guard = LOCK.lock().unwrap();
        without_color(|| {
            assert_eq!(
                result_line(ResultMark::Ok, "mihomo-v3", "(1.19.32)"),
                "✓ mihomo-v3  (1.19.32)"
            );
            assert_eq!(
                result_line(ResultMark::Updated, "a", "(1 -> 2)"),
                "↑ a  (1 -> 2)"
            );
            assert_eq!(
                result_line(ResultMark::Downgrade, "a", "(2 -> 1)"),
                "↓ a  (2 -> 1)"
            );
            assert_eq!(result_line(ResultMark::Ok, "a", ""), "✓ a");
            assert_eq!(
                result_message_line(ResultMark::Failed, "wps64", "download failed"),
                "✗ wps64: download failed"
            );
            assert_eq!(result_message_line(ResultMark::Warn, "a", "hi"), "! a: hi");
        });
    }

    /// Every mark resolves through an existing palette role — no result line
    /// invents a colour, and the detail stays the caller's to style.
    #[test]
    fn result_marks_reuse_the_palette() {
        let _guard = LOCK.lock().unwrap();
        with_color(|| {
            assert!(result_line(ResultMark::Updated, "a", "").contains("38;5;6m"));
            assert!(result_line(ResultMark::Downgrade, "a", "").contains("38;5;3m"));
            assert!(result_line(ResultMark::Ok, "a", "").contains("38;5;2m"));
            assert!(result_line(ResultMark::Failed, "a", "").contains("38;5;1m"));
            assert!(result_message_line(ResultMark::Warn, "a", "x").contains("38;5;3m"));
            assert!(
                result_line(ResultMark::Ok, "a", "DETAIL").contains("DETAIL"),
                "the detail is the caller's and passes through untouched"
            );
        });
    }

    /// A live screen takes the line only when it says it did; otherwise the
    /// caller keeps its own stream (the redirected / nothing-drawn path).
    #[test]
    fn routing_prefers_the_live_screen_only_when_it_takes_the_line() {
        struct Fake(bool);
        impl LiveScreen for Fake {
            fn line(&self, _text: &str) -> bool {
                self.0
            }
            fn progress(&self, _text: &str) -> bool {
                self.0
            }
            fn progress_end(&self) -> bool {
                self.0
            }
            fn progress_settle(&self, _text: &str) -> bool {
                self.0
            }
        }

        assert!(!route(None, "plain"));
        assert!(!route(Some(&Fake(false)), "unhandled"));
        assert!(route(Some(&Fake(true)), "drawn above the rows"));
    }
}
