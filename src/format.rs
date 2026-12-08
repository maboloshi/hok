//! CLI output formatting utilities.
//!
//! Pure presentation helpers — byte-size rendering and visual-width-aware
//! padding for terminal tables. No business logic and no I/O.

// ─── Human-readable size ────────────────────────────────────────────────────

/// Convert bytes to KB/MB/GB representation.
pub fn humansize(length: u64, with_unit: bool) -> String {
    let gb: f64 = 2.0_f64.powf(30_f64);
    let mb: f64 = 2.0_f64.powf(20_f64);
    let kb: f64 = 2.0_f64.powf(10_f64);

    let flength = length as f64;

    if flength > gb {
        let j = (flength / gb).round();

        if with_unit {
            format!("{} GB", j)
        } else {
            j.to_string()
        }
    } else if flength > mb {
        let j = (flength / mb).round();

        if with_unit {
            format!("{} MB", j)
        } else {
            j.to_string()
        }
    } else if flength > kb {
        let j = (flength / kb).round();

        if with_unit {
            format!("{} KB", j)
        } else {
            j.to_string()
        }
    } else if with_unit {
        format!("{} B", flength)
    } else {
        flength.to_string()
    }
}

/// Format a byte count the way Scoop's `filesize` does
/// (lib/core.ps1:328-345): binary units with one decimal place, and a plain
/// `n B` below 1 KB.
///
/// Upstream formats through `{0:n1}`, so its decimal separator and thousands
/// grouping follow the host culture; the CLI deliberately writes the same
/// `1.5 MB` shape everywhere.
pub fn filesize(length: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let length = length as f64;
    if length > GB {
        format!("{:.1} GB", length / GB)
    } else if length > MB {
        format!("{:.1} MB", length / MB)
    } else if length > KB {
        format!("{:.1} KB", length / KB)
    } else {
        format!("{} B", length as u64)
    }
}

// ─── Visual width ───────────────────────────────────────────────────────────

/// Visual width of one character: CJK counts as 2, everything else as 1.
fn char_width(c: char) -> usize {
    if c >= '\u{1100}'
        && (c <= '\u{115F}'
            || c == '\u{2329}'
            || c == '\u{232A}'
            || ('\u{2E80}'..='\u{9FFF}').contains(&c)
            || ('\u{A000}'..='\u{A4CF}').contains(&c)
            || ('\u{AC00}'..='\u{D7AF}').contains(&c)
            || ('\u{F900}'..='\u{FAFF}').contains(&c)
            || ('\u{FE30}'..='\u{FE6F}').contains(&c)
            || ('\u{FF01}'..='\u{FF60}').contains(&c)
            || ('\u{FFE0}'..='\u{FFE6}').contains(&c))
    {
        2
    } else {
        1
    }
}

/// Approximate visual width of a string in a terminal.
/// CJK characters count as 2, everything else as 1.
///
/// Use [`visible_width`] for an already-styled string (one carrying SGR
/// escapes); this function counts every character, escapes included.
pub fn visual_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Byte index just past the ANSI escape sequence that starts at `start`.
///
/// Handles the two shapes a styled line carries: CSI (`ESC [`, ending on the
/// first byte in `@..=~` — the introducer itself is in that range, so it must
/// not end the scan) and OSC (`ESC ]`, ending on BEL or `ESC \`). Any other
/// `ESC x` pair is a two-byte sequence. Returns `None` for an unterminated
/// sequence, which the caller then treats as plain text.
fn ansi_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let next = *bytes.get(start + 1)?;
    match next {
        b'[' => {
            let mut i = start + 2;
            while i < bytes.len() {
                if (0x40..=0x7e).contains(&bytes[i]) {
                    return Some(i + 1);
                }
                i += 1;
            }
            None
        }
        b']' => {
            let mut i = start + 2;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return Some(i + 1);
                }
                if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                    return Some(i + 2);
                }
                i += 1;
            }
            None
        }
        _ => Some(start + 2),
    }
}

/// Visual width of a styled string, skipping ANSI escape sequences.
pub fn visible_width(s: &str) -> usize {
    let mut width = 0;
    let mut i = 0;
    while i < s.len() {
        if s.as_bytes()[i] == 0x1b
            && let Some(end) = ansi_end(s, i)
        {
            i = end;
            continue;
        }
        let ch = s[i..].chars().next().expect("i is a char boundary");
        width += char_width(ch);
        i += ch.len_utf8();
    }
    width
}

/// Truncate a styled string to at most `width` terminal columns.
///
/// ANSI escape sequences pass through without counting toward the width, a
/// wide (CJK) character that does not fit in the last column is dropped
/// rather than split, and a cut inside styling gets a trailing reset so the
/// colour cannot leak into what is printed next. A string that already fits
/// is returned unchanged.
pub fn truncate_visual(s: &str, width: usize) -> String {
    if visible_width(s) <= width {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut column = 0;
    let mut styled = false;
    let mut i = 0;
    while i < s.len() {
        if s.as_bytes()[i] == 0x1b
            && let Some(end) = ansi_end(s, i)
        {
            styled = true;
            out.push_str(&s[i..end]);
            i = end;
            continue;
        }
        let ch = s[i..].chars().next().expect("i is a char boundary");
        let w = char_width(ch);
        if column + w > width {
            break;
        }
        column += w;
        out.push(ch);
        i += ch.len_utf8();
    }
    if styled {
        out.push_str("\x1b[0m");
    }
    out
}

/// Pad a string to a target visual width by appending spaces (left-align).
pub fn pad_visual(s: &str, width: usize) -> String {
    let vw = visual_width(s);
    if vw >= width {
        s.to_owned()
    } else {
        format!("{}{}", s, " ".repeat(width - vw))
    }
}

/// Pad a string to a target visual width by prepending spaces (right-align).
///
/// The numeric-column counterpart of [`pad_visual`]: a count or a size reads
/// best aligned on its right edge.
pub fn pad_visual_right(s: &str, width: usize) -> String {
    let vw = visual_width(s);
    if vw >= width {
        s.to_owned()
    } else {
        format!("{}{}", " ".repeat(width - vw), s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── humansize ────────────────────────────────────────────────────────────

    #[test]
    fn humansize_bytes_no_unit() {
        assert_eq!(humansize(100, false), "100");
    }

    #[test]
    fn humansize_bytes_with_unit() {
        assert_eq!(humansize(100, true), "100 B");
    }

    #[test]
    fn humansize_kb_with_unit() {
        assert_eq!(humansize(2 * 1024, true), "2 KB");
    }

    #[test]
    fn humansize_mb_with_unit() {
        assert_eq!(humansize(3 * 1024 * 1024, true), "3 MB");
    }

    #[test]
    fn humansize_gb_with_unit() {
        assert_eq!(humansize(4 * 1024 * 1024 * 1024, true), "4 GB");
    }

    // ── filesize (Scoop's `filesize`) ────────────────────────────────────────

    #[test]
    fn filesize_matches_scoop_shape() {
        // `{0:n1}` in each binary unit, and `n B` below 1 KB (upstream uses a
        // strict `-gt`, so exactly 1 KB is still bytes).
        assert_eq!(filesize(0), "0 B");
        assert_eq!(filesize(1023), "1023 B");
        assert_eq!(filesize(1024), "1024 B");
        assert_eq!(filesize(1536), "1.5 KB");
        assert_eq!(filesize(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(filesize(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    // ── visual_width / pad_visual ────────────────────────────────────────────

    #[test]
    fn visual_width_ascii_is_char_count() {
        assert_eq!(visual_width("curl"), 4);
    }

    #[test]
    fn visual_width_cjk_counts_double() {
        assert_eq!(visual_width("中文"), 4);
        assert_eq!(visual_width("a中b"), 4);
    }

    #[test]
    fn pad_visual_fills_to_width() {
        assert_eq!(pad_visual("ab", 4), "ab  ");
    }

    #[test]
    fn pad_visual_no_pad_when_wider() {
        assert_eq!(pad_visual("abcd", 4), "abcd");
    }

    #[test]
    fn pad_visual_cjk_uses_visual_width() {
        assert_eq!(pad_visual("中", 4), "中  ");
    }

    // ── pad_visual_right ─────────────────────────────────────────────────────

    #[test]
    fn pad_visual_right_prepends_spaces() {
        assert_eq!(pad_visual_right("ab", 4), "  ab");
        assert_eq!(pad_visual_right("2383", 6), "  2383");
    }

    #[test]
    fn pad_visual_right_no_pad_when_wider() {
        assert_eq!(pad_visual_right("abcd", 4), "abcd");
        assert_eq!(pad_visual_right("abcde", 4), "abcde");
    }

    #[test]
    fn pad_visual_right_cjk_uses_visual_width() {
        assert_eq!(pad_visual_right("中", 4), "  中");
    }

    // ── visible_width / truncate_visual ──────────────────────────────────────

    #[test]
    fn visible_width_skips_sgr_sequences() {
        assert_eq!(visible_width("\x1b[38;5;6mabc\x1b[0m"), 3);
        // CJK still counts double once the styling is skipped.
        assert_eq!(visible_width("\x1b[32m中\x1b[0m"), 2);
        assert_eq!(visible_width("plain"), 5);
    }

    #[test]
    fn truncate_visual_returns_a_fitting_string_unchanged() {
        // No reset is appended when nothing was cut: the input's own escapes
        // stay exactly as they were.
        assert_eq!(
            truncate_visual("\x1b[32mabc\x1b[0m", 3),
            "\x1b[32mabc\x1b[0m"
        );
        assert_eq!(truncate_visual("abc", 10), "abc");
    }

    #[test]
    fn truncate_visual_cuts_ascii_to_the_column_count() {
        assert_eq!(truncate_visual("abcdef", 3), "abc");
        assert_eq!(truncate_visual("abcdef", 0), "");
    }

    #[test]
    fn truncate_visual_does_not_split_a_wide_character() {
        // A CJK character needs its full two columns; one leftover column is
        // left blank instead of splitting the glyph.
        assert_eq!(truncate_visual("中a", 2), "中");
        assert_eq!(truncate_visual("中a", 3), "中a");
        assert_eq!(truncate_visual("中文", 3), "中");
    }

    #[test]
    fn truncate_visual_closes_styling_it_cut_into() {
        assert_eq!(
            truncate_visual("\x1b[32mabcdef\x1b[0m", 3),
            "\x1b[32mabc\x1b[0m"
        );
    }
}
