//! Manage shims (add / remove / list / inspect).

use clap::{ArgAction, Parser, Subcommand};
use libscoop::{
    Session, ShimDetails, ShimInfo, add_custom, list_shim_info, remove_by_name, shim_details,
    shim_file, shim_info,
};

use crate::format::{pad_visual, visual_width};
use crate::output::style;
use crate::{Result, output};

/// Manipulate shims
#[derive(Debug, Parser)]
pub struct Args {
    /// Manipulate global shim(s)
    ///
    /// `global = true` so it parses anywhere before `--`, like upstream's
    /// getopt (`lib/getopt.ps1:27-58`, `libexec/scoop-shim.ps1:50`):
    /// `hok shim list -g` and `hok shim -g list` are the same command.
    #[arg(short = 'g', long, global = true)]
    global: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Add a custom shim
    ///
    /// `hok shim add <name> <target> [args...]` — arguments starting with
    /// `-` must follow a `--` (POSIX-style option terminator).
    Add {
        /// `<name> <target> [args...]` — name, then the target command path
        /// (or a command name resolved through `PATH`), then any args
        ///
        /// One value per occurrence (not `2..`): a `-g` written between the
        /// values would otherwise end the pending group one value short and
        /// fail clap's minimum. The `<name> <target>` requirement is checked
        /// in the handler instead, with upstream's message.
        #[arg(required = true, num_args = 1..)]
        parts: Vec<String>,
    },
    /// Remove shims (CAUTION: may remove shims created by an app manifest)
    #[clap(alias = "rm")]
    Remove {
        /// Shim name(s)
        #[arg(required = true, action = ArgAction::Append)]
        names: Vec<String>,
    },
    /// List all shims (default), optionally filtered by regex pattern(s)
    #[clap(alias = "ls")]
    List {
        /// Regex pattern(s) to filter by
        #[arg(action = ArgAction::Append)]
        patterns: Vec<String>,
    },
    /// Show shim information for a specific app
    Info {
        /// Shim name
        name: String,
    },
    /// Alternate a shim's target source
    Alter {
        /// Shim name
        name: String,
    },
    /// Update the shim bodies
    Update {
        /// Shim name(s) to update (all shims when omitted)
        #[arg(action = ArgAction::Append)]
        names: Vec<String>,
    },
}

pub async fn execute(args: Args, session: &Session) -> Result<()> {
    // `-g/--global` switches the session so `shims_dir()` resolves to the
    // global shims directory for the operation.
    if args.global {
        session.set_global(true);
    }

    match args.command.unwrap_or(Command::List { patterns: vec![] }) {
        Command::Add { parts } => {
            // Upstream requires a target as well as a name
            // (`libexec/scoop-shim.ps1:93-98`), and says so with its own
            // message rather than a generic usage error.
            let [name, target, args @ ..] = parts.as_slice() else {
                output::err(hok_i18n::t!("cmd.shim_command_path_required"));
                return Err(crate::ExitCode(1).into());
            };
            // clap consumes the POSIX `--` terminator itself (upstream treats
            // the first `--` the same way, `libexec/scoop-shim.ps1:28-32`), so
            // everything after the target is a shim argument verbatim.
            match add_custom(session, name, target, args) {
                Ok(()) => {}
                // Scoop reports a missing `<command_path>` with its own exit
                // code 3 (`libexec/scoop-shim.ps1:114-123`) instead of a
                // generic failure.
                Err(libscoop::Error::ShimTargetMissing(path)) => {
                    output::err(hok_i18n::t!("error.shim_target_missing", path = path));
                    return Err(crate::ExitCode(3).into());
                }
                Err(err) => return Err(err.into()),
            }
            output::done(hok_i18n::t!("cmd.shim_added", name = name));
        }
        Command::Remove { names } => {
            let mut failed = Vec::new();
            for name in &names {
                if remove_by_name(session, name)? {
                    output::done(hok_i18n::t!("cmd.shim_removed_by_name", name = name));
                } else {
                    failed.push(name.clone());
                }
            }
            if !failed.is_empty() {
                for name in &failed {
                    output::err(hok_i18n::t!("cmd.shim_not_found", name = name));
                }
                // Each missing shim was already reported above (localized);
                // just exit nonzero — do not also print a hardcoded-English
                // summary via the top-level error path. Scoop reserves 3 for
                // "shim not found" (`libexec/scoop-shim.ps1:139`), which is
                // why 1 would be indistinguishable from a real failure.
                return Err(crate::ExitCode(3).into());
            }
        }
        Command::List { patterns } => {
            // Upstream drops the literal `*` before matching — `shim list *`
            // lists everything — and joins the rest into one regex
            // (`libexec/scoop-shim.ps1:143-155`).
            let patterns = patterns
                .into_iter()
                .filter(|p| p != "*")
                .collect::<Vec<_>>();
            let infos = list_shim_info(session, args.global)?;
            if infos.is_empty() {
                output::warn(hok_i18n::t!("cmd.shim_no_dir"));
                return Ok(());
            }
            // Compile the combined regex (Scoop joins patterns with `|`).
            let combined = patterns.join("|");
            let regex = if combined.is_empty() {
                None
            } else {
                match regex::Regex::new(&combined) {
                    Ok(re) => Some(re),
                    Err(e) => {
                        return Err(anyhow::anyhow!(hok_i18n::t!(
                            "cmd.shim_invalid_pattern",
                            pattern = combined,
                            e = e
                        )));
                    }
                }
            };
            let infos = infos
                .into_iter()
                .filter(|i| regex.as_ref().is_none_or(|re| re.is_match(&i.name)))
                .collect::<Vec<_>>();
            // A pattern that matches nothing renders nothing (upstream's
            // `Format-Table` over an empty pipeline prints no table either).
            if !infos.is_empty() {
                render(&infos);
            }
        }
        Command::Info { name } => {
            let path = locate_shim(session, &name, args.global, "info")?;
            // `-v` is the binary's global verbosity flag (upstream spells the
            // same intent as `scoop shim info <name> -v`), so the detailed body
            // block keys off the shared switch rather than a second `-v` this
            // subcommand cannot own.
            render_details(&shim_details(session, &path, output::show_steps()));
        }
        Command::Alter { name } => {
            let path = locate_shim(session, &name, args.global, "alter")?;
            let info = shim_info(session, &path);
            let alternatives = info.alternatives.split_whitespace().collect::<Vec<_>>();
            // Upstream needs at least the current source plus one alternative.
            if alternatives.len() < 2 {
                output::err(hok_i18n::t!("cmd.shim_no_alternatives", name = name));
                return Err(crate::ExitCode(2).into());
            }
            output::info(hok_i18n::t!("cmd.shim_alternatives_of", name = name));
            for (index, alternative) in alternatives.iter().enumerate() {
                output::named(format!("{index}."), alternative);
            }
            let Some(selected) = output::prompt_select(alternatives.len()) else {
                return Err(anyhow::anyhow!(hok_i18n::t!("cmd.shim_alter_cancelled")));
            };
            let new_app = alternatives[selected];
            match libscoop::alter_shim(session, &path, new_app)? {
                libscoop::AlterOutcome::Unchanged { source } => {
                    output::info(hok_i18n::t!(
                        "cmd.shim_already_from",
                        name = name,
                        source = source
                    ));
                }
                libscoop::AlterOutcome::Switched { new_app, .. } => {
                    output::progress(
                        hok_i18n::t!("cmd.shim_using_from", name = name, app = new_app),
                        "",
                    );
                    output::done(hok_i18n::t!("cmd.shim_alter_done"));
                }
            }
        }
        Command::Update { names } => {
            // Upstream updates the local scope, plus the global one when it is
            // already elevated; `-g` asks for the global scope alone.
            let scopes = if args.global {
                vec![true]
            } else if session.is_admin() {
                vec![false, true]
            } else {
                vec![false]
            };
            let mut skipped = Vec::new();
            for scope in scopes {
                session.set_global(scope);
                let scope_label = if scope {
                    hok_i18n::t!("cmd.shim_scope_global")
                } else {
                    hok_i18n::t!("cmd.shim_scope_local")
                };
                let detail = if names.is_empty() {
                    format!("({scope_label})")
                } else {
                    format!("({scope_label}) for {}", names.join(", "))
                };
                output::progress(hok_i18n::t!("cmd.shim_updating"), detail);
                let report = libscoop::update_shims(session, &names)?;
                output::done(hok_i18n::t!("cmd.shim_update_done"));
                skipped = report.skipped;
            }
            if !skipped.is_empty() {
                output::warn(hok_i18n::t!(
                    "cmd.shim_update_skipped",
                    count = skipped.len(),
                    names = skipped.join(", ")
                ));
                output::warn(hok_i18n::t!("cmd.shim_update_retry"));
            }
        }
    }

    Ok(())
}

/// Resolve a shim for `info`/`alter`, reproducing upstream's two not-found
/// outcomes: a shim that exists in the *other* scope exits 2 with a scope hint,
/// a shim that exists nowhere exits 3.
fn locate_shim(
    session: &Session,
    name: &str,
    global: bool,
    verb: &str,
) -> crate::Result<std::path::PathBuf> {
    // Upstream `Get-ShimFile` looks at the `.shim` metadata file first, then a
    // `.ps1` script shim; hok additionally accepts the other variants it can
    // generate.
    if let Some(path) = shim_file(session, name) {
        return Ok(path);
    }
    output::err(hok_i18n::t!("cmd.shim_not_found", name = name));
    session.set_global(!global);
    let other = shim_file(session, name);
    session.set_global(global);
    if other.is_none() {
        return Err(crate::ExitCode(3).into());
    }
    let scope = if global {
        hok_i18n::t!("cmd.shim_scope_local")
    } else {
        hok_i18n::t!("cmd.shim_scope_global")
    };
    let flag = if global { "" } else { " --global" };
    let hint = format!("hok shim {verb} {name}{flag}");
    let hint = if verb == "alter" {
        hok_i18n::t!("cmd.shim_other_scope_alter", scope = scope, cmd = hint)
    } else {
        hok_i18n::t!("cmd.shim_other_scope", scope = scope, cmd = hint)
    };
    output::info(hint);
    Err(crate::ExitCode(2).into())
}

/// One shim's five rendered cells, in upstream's column order
/// (`supporting/formats/ScoopTypes.Format.ps1xml:34-62`).
fn columns(info: &ShimInfo, yes: &str, no: &str) -> [String; 5] {
    [
        info.name.clone(),
        info.source.clone(),
        info.alternatives.clone(),
        if info.is_global { yes } else { no }.to_owned(),
        if info.is_hidden { yes } else { no }.to_owned(),
    ]
}

/// Lay out upstream's Name | Source | Alternatives | IsGlobal | IsHidden
/// table: an emphasized header, a dim dashed rule, then one line per shim.
///
/// Every column but the last is padded to its width; `IsHidden` is never
/// padded, so no rendered line carries trailing spaces.
fn layout(rows: &[[String; 5]], headers: [&str; 5]) -> Vec<String> {
    let mut widths = headers.map(visual_width);
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(visual_width(cell));
        }
    }

    let mut lines = vec![
        format!(
            "  {}  {}  {}  {}  {}",
            style::accent_bold(pad_visual(headers[0], widths[0])),
            style::accent_bold(pad_visual(headers[1], widths[1])),
            style::accent_bold(pad_visual(headers[2], widths[2])),
            style::accent_bold(pad_visual(headers[3], widths[3])),
            style::accent_bold(headers[4]),
        ),
        format!(
            "  {}  {}  {}  {}  {}",
            style::dim("-".repeat(widths[0])),
            style::dim("-".repeat(widths[1])),
            style::dim("-".repeat(widths[2])),
            style::dim("-".repeat(widths[3])),
            style::dim("-".repeat(widths[4])),
        ),
    ];

    for row in rows {
        lines.push(format!(
            "  {}  {}  {}  {}  {}",
            style::emphasis(pad_visual(&row[0], widths[0])),
            pad_visual(&row[1], widths[1]),
            pad_visual(&row[2], widths[2]),
            pad_visual(&row[3], widths[3]),
            row[4],
        ));
    }

    lines
}

/// Print the shim table with the localized headers.
fn render(infos: &[ShimInfo]) {
    let yes = hok_i18n::t!("cmd.shim_true");
    let no = hok_i18n::t!("cmd.shim_false");
    let name = hok_i18n::t!("cmd.shim_header_name");
    let source = hok_i18n::t!("cmd.shim_header_source");
    let alternatives = hok_i18n::t!("cmd.shim_header_alternatives");
    let is_global = hok_i18n::t!("cmd.shim_header_is_global");
    let is_hidden = hok_i18n::t!("cmd.shim_header_is_hidden");

    let rows = infos
        .iter()
        .map(|i| columns(i, &yes, &no))
        .collect::<Vec<_>>();

    for line in layout(
        &rows,
        [
            name.as_str(),
            source.as_str(),
            alternatives.as_str(),
            is_global.as_str(),
            is_hidden.as_str(),
        ],
    ) {
        println!("{line}");
    }
}

/// Render one shim as upstream's `Get-ShimInfo` property list.
///
/// Upstream returns a bare `PSCustomObject`, which PowerShell formats as
/// `Name : value` lines in insertion order; `-v` inserts `Body`/`Features`
/// before `Alternatives`/`IsGlobal`/`IsHidden`
/// (`lib/shim.ps1` → `Get-ShimInfo`). Field names are localized like the
/// `list` headers; values keep upstream's spelling/invariants.
fn render_details(details: &ShimDetails) {
    let yes = hok_i18n::t!("cmd.shim_true");
    let no = hok_i18n::t!("cmd.shim_false");
    let mut fields: Vec<(String, String)> = vec![
        (
            hok_i18n::t!("cmd.shim_field_name"),
            details.info.name.clone(),
        ),
        (
            hok_i18n::t!("cmd.shim_field_path"),
            details.info.path.display().to_string(),
        ),
        (
            hok_i18n::t!("cmd.shim_field_source"),
            details.info.source.clone(),
        ),
        (
            hok_i18n::t!("cmd.shim_field_type"),
            details.shim_type.clone(),
        ),
    ];
    let mut push = |label: String, value: String| fields.push((label, value));

    if let Some(target) = &details.target {
        push(hok_i18n::t!("cmd.shim_field_target"), target.clone());
    }
    if let Some(args) = &details.args {
        push(hok_i18n::t!("cmd.shim_field_args"), args.clone());
    }
    if let Some(cwd) = &details.cwd {
        push(hok_i18n::t!("cmd.shim_field_cwd"), cwd.clone());
    }
    if let Some(elevate) = details.elevate {
        push(
            hok_i18n::t!("cmd.shim_field_elevate"),
            (if elevate { &yes } else { &no }).clone(),
        );
    }
    if let Some(env) = &details.env {
        push(hok_i18n::t!("cmd.shim_field_env"), env.clone());
    }
    if let Some(diagnostics) = &details.diagnostics {
        push(
            hok_i18n::t!("cmd.shim_field_diagnostics"),
            diagnostics.clone(),
        );
    }
    if let Some(body) = &details.body {
        push(
            hok_i18n::t!("cmd.shim_field_body"),
            format!("{} ({})", body.version, body.origin),
        );
        let features = if body.features.is_empty() {
            hok_i18n::t!("cmd.shim_unknown")
        } else {
            body.features.join(" ")
        };
        push(hok_i18n::t!("cmd.shim_field_features"), features);
    }
    if !details.info.alternatives.is_empty() {
        push(
            hok_i18n::t!("cmd.shim_field_alternatives"),
            details.info.alternatives.clone(),
        );
    }
    push(
        hok_i18n::t!("cmd.shim_field_is_global"),
        (if details.info.is_global { &yes } else { &no }).clone(),
    );
    push(
        hok_i18n::t!("cmd.shim_field_is_hidden"),
        (if details.info.is_hidden { &yes } else { &no }).clone(),
    );

    let width = fields
        .iter()
        .map(|(label, _)| visual_width(label))
        .max()
        .unwrap_or(0);
    for (label, value) in fields {
        let pad = " ".repeat(width - visual_width(&label));
        let mut lines = value.split('\n');
        println!(
            "{}{pad} : {}",
            style::emphasis(&label),
            lines.next().unwrap_or_default()
        );
        for continuation in lines {
            // Continuation lines of a multi-line value (`Env`) start at the
            // value column so the field still reads as one block.
            println!("{:width$}{}", "", continuation, width = width + 3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::plain;

    fn info(
        name: &str,
        source: &str,
        alternatives: &str,
        is_global: bool,
        is_hidden: bool,
    ) -> ShimInfo {
        ShimInfo {
            name: name.to_owned(),
            path: std::path::PathBuf::from(format!("{name}.exe")),
            source: source.to_owned(),
            alternatives: alternatives.to_owned(),
            is_global,
            is_hidden,
        }
    }

    fn value_column(line: &str, value: &str) -> usize {
        let line = plain(line);
        let at = line.find(value).expect("the value is on the line");
        visual_width(&line[..at])
    }

    /// The five upstream columns line up (CJK names included), the last column
    /// is not padded, and no line carries trailing spaces.
    #[test]
    fn layout_aligns_the_five_columns() {
        let rows = vec![
            columns(
                &info("git", "gitapp", "gitapp extra", true, false),
                "True",
                "False",
            ),
            columns(
                &info("中文命令", "external", "", false, true),
                "True",
                "False",
            ),
        ];
        let lines = layout(
            &rows,
            ["Name", "Source", "Alternatives", "IsGlobal", "IsHidden"],
        );

        assert_eq!(lines.len(), 4, "header, rule and two rows");
        let plain_lines = lines.iter().map(|l| plain(l)).collect::<Vec<_>>();

        let source_col = 2 + visual_width("中文命令") + 2;
        let alternatives_col = source_col + visual_width("external") + 2;
        let global_col = alternatives_col + visual_width("Alternatives") + 2;
        let hidden_col = global_col + visual_width("IsGlobal") + 2;

        assert_eq!(value_column(&plain_lines[2], "gitapp"), source_col);
        assert_eq!(
            value_column(&plain_lines[2], "gitapp extra"),
            alternatives_col
        );
        assert_eq!(value_column(&plain_lines[2], "True"), global_col);
        assert_eq!(value_column(&plain_lines[2], "False"), hidden_col);
        assert_eq!(value_column(&plain_lines[3], "external"), source_col);
        assert_eq!(value_column(&plain_lines[3], "False"), global_col);
        assert_eq!(value_column(&plain_lines[3], "True"), hidden_col);

        assert!(
            plain_lines.iter().all(|l| !l.ends_with(' ')),
            "trailing spaces: {plain_lines:#?}"
        );
    }
}
