use iocraft::prelude::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::text::sanitize;

/// The message being written, and where in it the cursor is.
#[derive(Debug, Default)]
pub struct Editor {
    text: String,
    /// A byte offset, always between two graphemes.
    cursor: usize,
}

/// A row of the editor: its text, and the byte offset in the message where it starts.
struct EditorRow<'a> {
    start: usize,
    text: &'a str,
}

/// The editor as rows, and the row and column of the cursor.
pub struct EditorLayout {
    pub rows: Vec<String>,
    pub row: usize,
    /// Byte offset of the cursor in its row.
    pub at: usize,
}

impl Editor {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn insert(&mut self, text: &str) {
        // Terminals paste line breaks as carriage returns.
        let text = sanitize(&text.replace("\r\n", "\n").replace('\r', "\n"));
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        // What follows may have joined the last grapheme typed.
        while !self.is_boundary(self.cursor) {
            self.cursor += 1;
        }
    }

    /// Edits the text or moves the cursor. False if the key means nothing here.
    pub fn key(&mut self, key: &KeyEvent, width: usize) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter if alt => self.insert("\n"),
            KeyCode::Char('j') if control => self.insert("\n"),
            KeyCode::Char('a') if control => self.cursor = self.line_start(),
            KeyCode::Char('e') if control => self.cursor = self.line_end(),
            KeyCode::Char('u') if control => self.delete(self.line_start()),
            KeyCode::Char('w') if control => self.delete(self.word_start()),
            KeyCode::Char(c) if !control && !alt => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace if control || alt => self.delete(self.word_start()),
            KeyCode::Backspace => self.delete(self.before()),
            KeyCode::Delete => self.delete(self.after()),
            KeyCode::Left if control || alt => self.cursor = self.word_start(),
            KeyCode::Right if control || alt => self.cursor = self.word_end(),
            KeyCode::Left => self.cursor = self.before(),
            KeyCode::Right => self.cursor = self.after(),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Up => return self.move_row(-1, width),
            KeyCode::Down => return self.move_row(1, width),
            _ => return false,
        }
        true
    }

    fn is_boundary(&self, at: usize) -> bool {
        at == self.text.len()
            || self
                .text
                .grapheme_indices(true)
                .any(|(start, _)| start == at)
    }

    fn before(&self) -> usize {
        let last = self.text[..self.cursor].graphemes(true).next_back();
        self.cursor - last.map_or(0, str::len)
    }

    fn after(&self) -> usize {
        let next = self.text[self.cursor..].graphemes(true).next();
        self.cursor + next.map_or(0, str::len)
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        let rest = &self.text[self.cursor..];
        self.cursor + rest.find('\n').unwrap_or(rest.len())
    }

    fn word_start(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before
            .char_indices()
            .rfind(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8())
    }

    fn word_end(&self) -> usize {
        let rest = &self.text[self.cursor..];
        let word = rest.len() - rest.trim_start().len();
        let len = rest[word..].find(char::is_whitespace);
        self.cursor + len.map_or(rest.len(), |len| word + len)
    }

    /// Deletes what is between the cursor and `to`.
    fn delete(&mut self, to: usize) {
        let range = self.cursor.min(to)..self.cursor.max(to);
        self.cursor = range.start;
        self.text.replace_range(range, "");
    }

    fn rows(&self, width: usize) -> Vec<EditorRow<'_>> {
        let mut rows = Vec::new();
        let mut start = 0;
        for line in self.text.split('\n') {
            let mut from = 0;
            let mut used = 0;
            for (at, grapheme) in line.grapheme_indices(true) {
                // The last column stays free for the cursor.
                if used + grapheme.width() >= width.max(3) {
                    rows.push(EditorRow {
                        start: start + from,
                        text: &line[from..at],
                    });
                    from = at;
                    used = 0;
                }
                used += grapheme.width();
            }
            rows.push(EditorRow {
                start: start + from,
                text: &line[from..],
            });
            start += line.len() + 1;
        }
        rows
    }

    pub fn layout(&self, width: usize) -> EditorLayout {
        let rows = self.rows(width);
        let row = rows
            .iter()
            .rposition(|row| row.start <= self.cursor)
            .unwrap_or(0);
        EditorLayout {
            row,
            at: self.cursor - rows[row].start,
            rows: rows.iter().map(|row| row.text.to_owned()).collect(),
        }
    }

    fn move_row(&mut self, by: isize, width: usize) -> bool {
        let layout = self.layout(width);
        let rows = self.rows(width);
        let Some(target) = layout
            .row
            .checked_add_signed(by)
            .and_then(|row| rows.get(row))
        else {
            return false;
        };
        let column = layout.rows[layout.row][..layout.at].width();
        let mut used = 0;
        let mut at = 0;
        for grapheme in target.text.graphemes(true) {
            if used + grapheme.width() > column {
                break;
            }
            used += grapheme.width();
            at += grapheme.len();
        }
        self.cursor = target.start + at;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iocraft::prelude::KeyEventKind;

    fn press(editor: &mut Editor, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let mut key = KeyEvent::new(KeyEventKind::Press, code);
        key.modifiers = modifiers;
        editor.key(&key, 10)
    }

    #[test]
    fn edits_at_the_cursor() {
        let none = KeyModifiers::empty();
        let mut editor = Editor::default();
        for c in "ação 👨‍👩‍👧x".chars() {
            press(&mut editor, KeyCode::Char(c), none);
        }
        press(&mut editor, KeyCode::Left, none);
        press(&mut editor, KeyCode::Backspace, none);
        assert_eq!(editor.text, "ação x");
        press(&mut editor, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(editor.text, "x");
        press(&mut editor, KeyCode::Enter, KeyModifiers::ALT);
        press(&mut editor, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert_eq!(editor.take(), "\n\nx");
        editor.insert("a\r\nb\rc\u{1b}[31m");
        assert_eq!(editor.text, "a\nb\nc");
    }

    #[test]
    fn moves_over_wrapped_rows() {
        let none = KeyModifiers::empty();
        let mut editor = Editor::default();
        editor.insert("0123456789ab\nxy");
        let layout = editor.layout(10);
        assert_eq!(layout.rows, ["012345678", "9ab", "xy"]);
        assert_eq!((layout.row, layout.at), (2, 2));
        assert!(press(&mut editor, KeyCode::Up, none));
        assert!(press(&mut editor, KeyCode::Up, none));
        assert_eq!(editor.cursor, 2);
        assert!(!press(&mut editor, KeyCode::Up, none));
        press(&mut editor, KeyCode::End, none);
        assert_eq!(editor.cursor, 12);
    }
}
