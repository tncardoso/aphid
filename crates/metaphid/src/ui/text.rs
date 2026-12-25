use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// `text` without what could drive the terminal or reorder the screen: escape
/// sequences, control characters, direction overrides. Tabs become spaces.
pub fn sanitize(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => skip_control_sequence(&mut chars),
                Some(']' | 'P' | 'X' | '^' | '_') => skip_string(&mut chars),
                // Two-byte escapes may have intermediates, as in ESC ( B.
                Some(' '..='/') => {
                    chars.next();
                }
                _ => {}
            },
            '\u{9b}' => skip_control_sequence(&mut chars),
            '\n' => clean.push('\n'),
            '\t' => clean.push_str("    "),
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => clean.push(c),
        }
    }
    clean
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn skip_control_sequence(chars: &mut Chars) {
    while let Some(c) = chars.next_if(|c| matches!(c, ' '..='~')) {
        if matches!(c, '@'..='~') {
            break;
        }
    }
}

/// Skips to the end of a string sequence. One without an end stops at the line.
fn skip_string(chars: &mut Chars) {
    while let Some(c) = chars.next_if(|c| *c != '\n') {
        match c {
            '\u{7}' | '\u{9c}' => break,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                break;
            }
            _ => {}
        }
    }
}

/// Splits `text` into rows of at most `width` columns, at spaces where it can.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    text.split('\n')
        .flat_map(|line| wrap_line(line, width.max(2)))
        .collect()
}

fn wrap_line(line: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for word in line.split_word_bounds() {
        let size = word.width();
        if used + size <= width {
            row.push_str(word);
            used += size;
            continue;
        }
        if word.trim().is_empty() {
            // The break takes the place of the blank.
            rows.push(std::mem::take(&mut row));
            used = 0;
            continue;
        }
        if size <= width {
            // Keep what is attached to the word, such as "(" or "src/", with it.
            let from = row.rfind(' ').map_or(0, |space| space + 1);
            let attached = if from > 0 && row[from..].width() + size <= width {
                row.split_off(from)
            } else {
                String::new()
            };
            rows.push(row.trim_end().to_owned());
            row = attached + word;
            used = row.width();
            continue;
        }
        for grapheme in word.graphemes(true) {
            if used + grapheme.width() > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push_str(grapheme);
            used += grapheme.width();
        }
    }
    rows.push(row);
    rows
}

/// `text` in at most `width` columns, with an ellipsis if it was cut.
pub fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut cut = String::new();
    let mut used = 1;
    for grapheme in text.graphemes(true) {
        used += grapheme.width();
        if used > width {
            break;
        }
        cut.push_str(grapheme);
    }
    if width > 0 {
        cut.push('…');
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_what_drives_a_terminal() {
        for (raw, clean) in [
            ("a\u{1b}[31mred\u{1b}[0m b", "ared b"),
            ("\u{1b}]0;title\u{7}x", "x"),
            ("\u{1b}]8;;http://a\u{1b}\\link\u{1b}]8;;\u{1b}\\", "link"),
            ("\u{1b}Pq#0\u{1b}\\z", "z"),
            ("\u{1b}(Bok\u{1b}", "ok"),
            ("\u{9b}2Jx\r\ny\u{8}", "x\ny"),
            ("\u{1b}]open\nnext", "\nnext"),
            ("a\tb\u{202e}c", "a    bc"),
        ] {
            assert_eq!(sanitize(raw), clean, "{raw:?}");
        }
    }

    #[test]
    fn wraps_at_spaces_and_never_past_the_width() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(wrap("a\n\nb", 8), ["a", "", "b"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(
            wrap("see src/main.rs", 12),
            ["see ", "src/main.rs"].map(str::trim_end)
        );
        let text = "日本語のテキスト and (some) long-ish words/with/paths 👾👾👾 x";
        for width in 2..30 {
            let rows = wrap(text, width);
            assert!(
                rows.iter().all(|row| row.width() <= width),
                "{width}: {rows:?}"
            );
            let letters = |text: &str| text.replace(' ', "");
            assert_eq!(letters(&rows.concat()), letters(text));
        }
    }

    #[test]
    fn fit_marks_the_cut() {
        assert_eq!(fit("hello", 5), "hello");
        assert_eq!(fit("hello!", 5), "hell…");
        assert_eq!(fit("日本語", 4), "日…");
    }
}
