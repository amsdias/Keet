//! What changed in each version: `CHANGELOG.md`, built into Keet, because a
//! package manager shows nobody the release notes. The `n` box, `keet
//! --whats-new` and the line at the first start after an update all read it,
//! and the release workflow takes the GitHub release's text from it.

use ratatui::text::Line;

use crate::resume::ResumeState;
use crate::theme::Palette;
use crate::tui;

const NOTES: &str = include_str!("../CHANGELOG.md");

/// The newest version the notes tell of.
pub fn latest() -> &'static str {
    NOTES.lines().find_map(|l| l.strip_prefix("## ")).unwrap_or_default()
}

/// What to say at startup: the notes are news to whoever last ran a Keet
/// without them. A first launch (no session saved) has nothing to compare.
pub fn notice(saved: Option<&ResumeState>) -> Option<String> {
    (saved?.notes_seen.as_deref() != Some(latest())).then(|| format!("Updated to {} · n: what's new", latest()))
}

/// The notes for `width` columns. Of Markdown the file uses `## version`,
/// `### section`, `- item`, plain paragraphs, each on one line, and backticks.
pub fn lines(width: usize, p: &Palette) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut under_version = false; // its first section needs no gap
    // (The first line is the file's own title.)
    for l in NOTES.lines().skip(1).filter(|l| !l.is_empty()) {
        if l.starts_with('#') && !under_version {
            out.push(Line::default());
        }
        under_version = l.starts_with("## ");
        let (lead, text, style) = if let Some(version) = l.strip_prefix("## ") {
            ("", version, p.accent.patch(p.bold))
        } else if let Some(section) = l.strip_prefix("### ") {
            ("", section, p.fg.patch(p.bold))
        } else if let Some(item) = l.strip_prefix("- ") {
            ("  · ", item, p.fg)
        } else if out.is_empty() {
            ("", l, p.accent) // the link to the repository, over the versions
        } else {
            ("  ", l, p.fg)
        };
        let indent = tui::width(lead);
        let mut code = false; // between backticks, over a wrap too
        for (n, row) in tui::wrap(text, width.saturating_sub(indent)).iter().enumerate() {
            let mut line = tui::LineBuf::new();
            line.styled(if n == 0 { lead } else { &"    "[..indent] }, style);
            for (i, part) in row.split('`').enumerate() {
                code ^= i > 0;
                line.styled(part, if code { p.accent } else { style });
            }
            out.push(tui::truncate(line.into_line(), width));
        }
    }
    out
}

/// `keet --whats-new`. (A closed pipe, `| head`, is no error.)
pub fn print() {
    use std::io::Write;
    let p = crate::theme::palette(crate::theme::ThemeKind::Classic);
    let text: String = lines(80, p).iter().map(|l| tui::plain(l) + "\n").collect();
    let _ = std::io::stdout().write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(json: &str) -> ResumeState {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn only_someone_who_updated_is_told() {
        assert_eq!(notice(None), None, "a first launch");
        let told = notice(Some(&saved("{}"))).expect("2.4.0 and before saved no version");
        assert!(told.contains(latest()) && told.contains("n: what's new"), "{told}");
        assert!(notice(Some(&saved(r#"{"notes_seen": "2.3.0"}"#))).is_some());
        let seen = format!(r#"{{"notes_seen": "{}"}}"#, latest());
        assert_eq!(notice(Some(&saved(&seen))), None, "once");
    }

    /// The release workflow looks for `## <version>`, and a package's Keet
    /// must not be newer than its notes.
    #[test]
    fn the_notes_cover_this_version() {
        let versions: Vec<&str> = NOTES.lines().filter_map(|l| l.strip_prefix("## ")).collect();
        assert_eq!(versions.first(), Some(&latest()));
        assert!(versions.contains(&env!("CARGO_PKG_VERSION")), "{versions:?}");
        assert!(versions.iter().all(|v| v.split('.').count() == 3 && v.split('.').all(|n| n.parse::<u32>().is_ok())), "{versions:?}");
    }

    #[test]
    fn the_notes_read_as_text_at_any_width() {
        let p = crate::theme::palette(crate::theme::ThemeKind::Classic);
        for width in 1..100 {
            let lines = lines(width, p);
            assert!(lines.len() > 100, "{width}: {} lines", lines.len());
            for l in &lines {
                assert!(tui::Cols::cols(l) <= width, "{width}: {:?}", tui::plain(l));
            }
        }
        let text: Vec<String> = lines(76, p).iter().map(tui::plain).collect();
        assert_eq!(text[..3], ["https://github.com/amsdias/Keet", "", latest()], "the link, then the newest version; no title of the file");
        // Only what `lines` understands is written in the file.
        for l in &text {
            assert!(!l.contains('`') && !l.contains("**") && !l.contains("](") && !l.starts_with('#'), "Markdown left over: {l:?}");
        }
        assert!(text.iter().any(|l| l.starts_with("  · ")), "bullets");
        assert!(text.iter().any(|l| l.starts_with("    ") && !l.trim().is_empty()), "a bullet's next rows sit under its text");
        // A key or a command stands out, also where it wraps.
        let accent = |w| lines(w, p).iter().skip(3).flat_map(|l| l.spans.clone()).filter(|s| s.style == p.accent).map(|s| s.content.to_string()).collect::<String>();
        assert!(accent(76).starts_with("nkeet --whats-new"), "{}", &accent(76)[..40]);
        assert_eq!(accent(30).replace(' ', ""), accent(76).replace(' ', ""));
        assert!(text.windows(2).all(|w| !(w[0].is_empty() && w[1].is_empty())), "one blank row at most");
    }
}
