//! Shared width and cutting helpers for plain text (the renderers' styled
//! lines have theirs in `tui`, built on these), and `sanitize_display` for
//! untrusted text.

use ratatui::buffer::CellWidth;
use unicode_segmentation::UnicodeSegmentation;

/// Columns `text` (plain, no escapes) takes AS RATATUI DRAWS IT: grapheme
/// by grapheme, each measured by ratatui's own `CellWidth`, a grapheme with
/// a control character in it not drawn at all (`Buffer::set_stringn`). Hand-
/// written rules for emoji sequences, flags, variation selectors and joiners
/// disagreed with the drawing in a new case every time one was fixed (a
/// joiner after CJK, between Sinhala letters, ⌚ + VS15); a measure that is
/// not the drawing's own ends up a column off somewhere.
pub(crate) fn plain_width(text: &str) -> usize {
    // The visualisations' lines (braille, blocks, ASCII) are all single
    // cells: splitting them into graphemes cost as much as drawing them.
    if text.chars().all(single_cell) {
        return text.chars().count();
    }
    text.graphemes(true).map(grapheme_width).sum()
}

/// A character that is one cell on its own and never part of a longer
/// grapheme: ASCII, box drawing, blocks, braille — what the visualisations
/// draw with — and accented Latin letters (Latin-1, Latin Extended-A: most
/// European titles), precomposed, so one char each. Not the soft hyphen
/// (U+00AD); not © ® ▪ ▫ ▶ ◀ ◻ ◼ (emoji glyphs: after a joiner they join
/// the emoji before them); not ◽ ◾ (two cells wide). Each is checked against
/// ratatui's drawing and the grapheme rules
/// (`tui::tests::every_single_cell_character_is_one_cell_as_drawn`); a mark
/// after one is not in the set, so such a string takes the full path.
pub(crate) fn single_cell(c: char) -> bool {
    matches!(
        c,
        ' '..='~'
            | '\u{00A0}'..='\u{00A8}'
            | '\u{00AA}'..='\u{00AC}'
            | '\u{00AF}'..='\u{017F}'
            | '\u{2500}'..='\u{25A9}'
            | '\u{25AC}'..='\u{25B5}'
            | '\u{25B7}'..='\u{25BF}'
            | '\u{25C1}'..='\u{25FA}'
            | '\u{25FF}'
            | '\u{2800}'..='\u{28FF}'
    )
}

/// Columns one grapheme takes as drawn.
pub(crate) fn grapheme_width(g: &str) -> usize {
    if g.contains(char::is_control) { 0 } else { usize::from(g.cell_width()) }
}

/// `s` cut to at most `max_cols` columns, between graphemes: a wide one that
/// would straddle the edge is left out, a combining mark stays with its base.
pub(crate) fn cut_to_width(s: &str, max_cols: usize) -> &str {
    // Plain single-cell text (most titles, every playlist row each frame):
    // one column a char, no grapheme splitting.
    if s.chars().all(single_cell) {
        return s.char_indices().nth(max_cols).map_or(s, |(end, _)| &s[..end]);
    }
    let mut cols = 0;
    for (i, g) in s.grapheme_indices(true) {
        cols += grapheme_width(g);
        if cols > max_cols {
            return &s[..i];
        }
    }
    s
}

/// Plain text cut into rows of at most `width` columns, in one pass, between
/// graphemes (a flag, a joined emoji, an emoji and its variation selector, a
/// letter and its marks stay whole); one wider than a row (a 2-column glyph
/// in a 1-column row) takes a row alone. Every row is a slice of `s`, and
/// together they are all of it.
pub(crate) fn split_columns(s: &str, width: usize) -> Vec<&str> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let (mut start, mut cols) = (0, 0);
    for (i, g) in s.grapheme_indices(true) {
        let w = grapheme_width(g);
        if w > 0 && cols > 0 && cols + w > width {
            rows.push(&s[start..i]);
            start = i;
            cols = 0;
        }
        cols += w;
    }
    if start < s.len() || rows.is_empty() {
        rows.push(&s[start..]);
    }
    rows
}

/// Plain-text truncation to `max_width` columns, with a trailing ellipsis
/// when it actually cuts.
pub(crate) fn truncate_plain(s: &str, max_width: usize) -> String {
    if plain_width(s) <= max_width {
        s.to_string()
    } else if max_width > 1 {
        format!("{}…", cut_to_width(s, max_width - 1))
    } else {
        cut_to_width(s, max_width).to_string()
    }
}

/// Join `segments` with `sep`, keeping as many as fit in `width` columns and
/// dropping the rest WHOLE from the end — cutting the joined line mid-way left
/// half a word or a separator dangling at the edge. A first segment too long
/// on its own is cut with an ellipsis.
pub(crate) fn fit_segments(segments: &[String], sep: &str, width: usize) -> String {
    let mut out = String::new();
    for (i, seg) in segments.iter().enumerate() {
        let candidate = if i == 0 { seg.clone() } else { format!("{out}{sep}{seg}") };
        if plain_width(&candidate) > width {
            if i == 0 {
                return truncate_plain(seg, width);
            }
            break;
        }
        out = candidate;
    }
    out
}

/// Make untrusted text (tags, filenames, LRCLIB lyrics) safe to put in a frame
/// line: every control character — C0 (including ESC, `\n`, `\r`, tab), DEL
/// and C1 (including the 8-bit CSI U+009B) — becomes a space. Printed raw, a
/// newline added a physical row the FrameWriter never counted, and an ESC was
/// executed by the terminal: LRCLIB lyrics are user-submitted remote content,
/// and a query sequence smuggled in there has its reply delivered on stdin as
/// keystrokes (the exact hazard behind CLAUDE.md's "never query the terminal").
///
/// Bidirectional controls (embeddings, overrides, isolates, LRM/RLM) are
/// dropped: they take no column, but in a bidi-aware terminal an override in
/// a title (U+202E) reverses everything after it on the row — the separators,
/// the time, the next column — and an unclosed one runs to the end of the line.
/// Right-to-left SCRIPT is left alone; the terminal orders it itself.
pub(crate) fn sanitize_display(s: &str) -> String {
    s.chars()
        .filter(|c| !is_bidi_control(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_drop_whole_from_the_end_never_leaving_a_separator() {
        let segs = ["track 1 of 4", "16-bit stereo", "44.1k", "eq Rock"].map(String::from);
        assert_eq!(fit_segments(&segs, "  ·  ", 100), "track 1 of 4  ·  16-bit stereo  ·  44.1k  ·  eq Rock");
        // "eq Rock" no longer fits: it goes, and its separator with it.
        assert_eq!(fit_segments(&segs, "  ·  ", 40), "track 1 of 4  ·  16-bit stereo  ·  44.1k");
        assert_eq!(fit_segments(&segs, "  ·  ", 20), "track 1 of 4");
        // Even the first does not fit: it is cut (with an ellipsis).
        assert_eq!(fit_segments(&segs, "  ·  ", 8), "track 1…");
        assert_eq!(fit_segments(&segs, "  ·  ", 0), "");
    }

    #[test]
    fn bidi_controls_are_dropped_from_untrusted_text() {
        assert_eq!(sanitize_display("ab\u{202E}cd\u{202C}"), "abcd");
        assert_eq!(sanitize_display("\u{2067}x\u{2069}\u{200F}"), "x");
        assert_eq!(sanitize_display("שלום"), "שלום", "right-to-left script stays");
    }

    #[test]
    fn flags_measure_as_one_glyph_and_are_never_split() {
        // A flag is TWO regional indicators drawn as one 2-column glyph.
        let pt = "\u{1F1F5}\u{1F1F9}"; // 🇵🇹
        assert_eq!(plain_width(pt), 2);
        assert_eq!(plain_width(&format!("{pt}{pt}")), 4, "two flags");
        assert_eq!(cut_to_width(&format!("{pt}{pt}"), 3), pt, "the cut never halves a flag");
        assert_eq!(cut_to_width(&format!("a{pt}"), 2), "a", "nor leaves half of one");
    }

    #[test]
    fn emoji_sequences_measure_as_drawn() {
        // Counted char by char, these measured wider or narrower than the two
        // columns a terminal draws, and the frame drifted.
        assert_eq!(plain_width("\u{2764}\u{FE0F}"), 2, "VS16 makes ❤ an emoji (2 cols)");
        assert_eq!(plain_width("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"), 2, "ZWJ family");
        assert_eq!(plain_width("\u{1F44D}\u{1F3FD}"), 2, "skin-tone modifier");
        assert_eq!(plain_width("a\u{2764}\u{FE0F}b"), 4);
        // Cutting never splits a sequence.
        assert_eq!(cut_to_width("\u{1F468}\u{200D}\u{1F469}x", 2), "\u{1F468}\u{200D}\u{1F469}");
    }

    #[test]
    fn a_joiner_between_letters_joins_nothing() {
        // Sinhala and Malayalam write the zero-width joiner inside words
        // (ශ්‍රී): the letter after it is a letter of its own, as wide as
        // ratatui draws it. Only an emoji joins the one after it.
        for text in ["\u{0DC1}\u{0DCA}\u{200D}\u{0DBB}\u{0DD3}", "a\u{200D}b", "\u{0D28}\u{0D4D}\u{200D}\u{0D31}"] {
            let drawn = crate::tui::width(text);
            assert_eq!(plain_width(text), drawn, "{text:?}");
        }
        assert_eq!(plain_width("a\u{200D}b"), 2);
        assert_eq!(split_columns("ab\u{200D}cd", 2), ["ab\u{200D}", "cd"]);
        // A text-style ❤ (no VS16) is no emoji to join either.
        assert_eq!(plain_width("\u{2764}\u{200D}x"), 2);
        // Emoji still join, as ratatui measures them: 👩‍❤️‍👨, ❤️‍🔥, 👩🏽‍💻, 👨‍👩‍👧.
        for text in [
            "\u{1F469}\u{200D}\u{2764}\u{FE0F}\u{200D}\u{1F468}",
            "\u{2764}\u{FE0F}\u{200D}\u{1F525}",
            "\u{1F469}\u{1F3FD}\u{200D}\u{1F4BB}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
        ] {
            assert_eq!(plain_width(text), 2, "{text:?}");
            assert_eq!(crate::tui::width(text), 2, "{text:?}");
        }
    }

    #[test]
    fn a_joined_emoji_with_a_variation_selector_is_one_glyph() {
        // 👩‍❤️‍👨: the ❤'s VS16 sits inside the joined sequence, which is drawn
        // as one 2-column glyph. Counted as ❤ + VS16 it measured 3 columns,
        // and a cut could fall between the ❤ and its selector.
        let couple = "\u{1F469}\u{200D}\u{2764}\u{FE0F}\u{200D}\u{1F468}";
        assert_eq!(plain_width(couple), 2);
        assert_eq!(plain_width("\u{2764}\u{FE0F}\u{200D}\u{1F525}"), 2, "❤️‍🔥");
        assert_eq!(plain_width(&format!("{couple}{couple}")), 4, "two of them");
        assert_eq!(plain_width(&format!("{couple}\u{2764}\u{FE0F}")), 4, "the join ends with the glyph");
        assert_eq!(cut_to_width(&format!("{couple}x"), 2), couple);
        let word = format!("aaaaaaaa{couple}");
        assert_eq!(split_columns(&word, 10), [word.as_str()], "it fits in 10");
        assert_eq!(split_columns(&word, 9), ["aaaaaaaa", couple]);
    }

    #[test]
    fn truncate_plain_adds_ellipsis_only_when_cutting() {
        assert_eq!(truncate_plain("hello", 10), "hello");
        assert_eq!(truncate_plain("hello", 4), "hel…");
        assert_eq!(truncate_plain("hello", 1), "h");
    }

    #[test]
    fn widths_are_display_columns_not_chars() {
        // CJK and most emoji take two terminal columns. Counting chars let a
        // 35-char Japanese title "fit" 35 columns while drawing ~70, wrapping
        // the row and drifting every frame after it.
        assert_eq!(plain_width("日本語"), 6);
        // Combining marks add no width: e + U+0301 is one column.
        assert_eq!(plain_width("e\u{301}"), 1);
        // Control characters draw nothing.
        assert_eq!(plain_width("a\tb"), 2);
    }

    #[test]
    fn truncation_never_exceeds_the_column_budget() {
        let title = "日本語の歌のタイトルですとても長い";
        for max in 0..30 {
            let p = truncate_plain(title, max);
            assert!(plain_width(&p) <= max, "truncate_plain({max}) drew {} cols: {p}", plain_width(&p));
            let a = cut_to_width(title, max);
            assert!(plain_width(a) <= max, "cut_to_width({max}) drew {} cols", plain_width(a));
        }
        // A wide char that would straddle the edge is left out, not split.
        assert_eq!(cut_to_width("a日本", 2), "a");
        assert_eq!(truncate_plain("日本語の歌", 5), "日本…");
        // A combining mark stays with its base character.
        assert_eq!(cut_to_width("e\u{301}x", 1), "e\u{301}");
    }

    #[test]
    fn untrusted_text_cannot_carry_control_characters() {
        // Tags and LRCLIB lyrics (user-submitted, remote) went straight into
        // frame lines: a `\n` added a physical row and an ESC was executed — including query sequences whose replies arrive on
        // stdin as keystrokes.
        assert_eq!(sanitize_display("a\x1B[6nb"), "a [6nb");
        assert_eq!(sanitize_display("line1\nline2\r"), "line1 line2 ");
        assert_eq!(sanitize_display("tab\there"), "tab here");
        assert_eq!(sanitize_display("c1\u{9b}6n"), "c1 6n", "8-bit CSI too");
        assert_eq!(sanitize_display("日本語 é"), "日本語 é", "printable text untouched");
    }
}
