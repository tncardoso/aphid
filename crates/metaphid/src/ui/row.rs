use unicode_width::UnicodeWidthStr;

use super::text::{fit, sanitize, wrap};
use crate::log::MessageKind;

/// How a piece of text looks. The palette is in `super::content`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Strong,
    Dim,
    Accent,
    Problem,
    Cursor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

/// One row of the screen.
pub type Row = Vec<Span>;

pub fn span(text: impl Into<String>, style: Style) -> Span {
    Span {
        text: text.into(),
        style,
    }
}

/// Prose is hard to read in longer rows, however wide the terminal is.
const PROSE_COLUMNS: usize = 100;
const RESULT_ROWS: usize = 3;

/// The rows of a message in the chat.
pub fn message(kind: MessageKind, text: &str, width: usize) -> Vec<Row> {
    let text = sanitize(text);
    let prose = width.min(PROSE_COLUMNS).saturating_sub(2);
    let block = |mark: &str, style: Style| -> Vec<Row> {
        wrap(text.trim(), prose)
            .into_iter()
            .enumerate()
            .map(|(n, row)| {
                let mark = if n == 0 { mark } else { "  " };
                vec![span(mark, Style::Accent), span(row, style)]
            })
            .collect()
    };
    match kind {
        MessageKind::User => block("› ", Style::Strong),
        MessageKind::Assistant => block("  ", Style::Plain),
        MessageKind::Note => block("  ", Style::Problem),
        MessageKind::Tool => vec![tool(&text, width)],
        MessageKind::ToolResult => result(&text, width),
    }
}

/// A tool call on one row: the tool, then what it works on.
fn tool(text: &str, width: usize) -> Row {
    let (name, input) = text.split_once(' ').unwrap_or((text, ""));
    let subject = subject(input).unwrap_or_else(|| input.to_owned());
    let subject = sanitize(&subject).replace('\n', " ");
    let room = width.saturating_sub(name.width() + 3);
    vec![
        span(format!("  {name} "), Style::Accent),
        span(fit(&subject, room), Style::Dim),
    ]
}

/// The part of a tool's input that tells one call from another.
fn subject(input: &str) -> Option<String> {
    const TELLING: [&str; 8] = [
        "command",
        "file_path",
        "path",
        "pattern",
        "query",
        "url",
        "description",
        "prompt",
    ];
    let input: serde_json::Value = serde_json::from_str(input).ok()?;
    let found = TELLING.iter().find_map(|key| input.get(key)?.as_str());
    found.map(str::to_owned)
}

fn result(text: &str, width: usize) -> Vec<Row> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let row = |text: &str| {
        vec![span(
            format!("    {}", fit(text, width.saturating_sub(4))),
            Style::Dim,
        )]
    };
    // One line more is not worth a row that says so.
    let shown = if lines.len() <= RESULT_ROWS + 1 {
        lines.len()
    } else {
        RESULT_ROWS
    };
    let mut rows: Vec<Row> = lines[..shown].iter().map(|line| row(line)).collect();
    if shown < lines.len() {
        rows.push(row(&format!("… {} more lines", lines.len() - shown)));
    }
    if rows.is_empty() {
        rows.push(row("(no output)"));
    }
    rows
}

/// `left` and `right` at the two ends of a row; only `left` if both do not fit.
pub fn ends(left: Vec<Span>, right: Span, width: usize) -> Row {
    let mut row = Vec::new();
    let mut used = 0;
    for mut part in left {
        part.text = fit(&part.text, width - used);
        used += part.text.width();
        row.push(part);
    }
    if let Some(gap @ 2..) = width.checked_sub(used + right.text.width()) {
        row.push(span(" ".repeat(gap), Style::Plain));
        row.push(right);
    }
    row
}

#[cfg(test)]
pub fn plain(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let text: String = row.iter().map(|span| span.text.as_str()).collect();
            text.trim_end().to_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_take_their_form() {
        let rows = |kind, text| plain(&message(kind, text, 20));
        assert_eq!(rows(MessageKind::User, "hi\nthere"), ["› hi", "  there"]);
        assert_eq!(
            rows(
                MessageKind::Tool,
                r#"Bash {"command":"ls -la /a/long/path","description":"x"}"#
            ),
            ["  Bash ls -la /a/lo…"]
        );
        assert_eq!(
            rows(MessageKind::Tool, "Odd {\"x\":1}"),
            ["  Odd {\"x\":1}"]
        );
        assert_eq!(
            rows(MessageKind::ToolResult, "a\nb\n\nc\nd\ne"),
            ["    a", "    b", "    c", "    … 2 more lines"]
        );
        assert_eq!(rows(MessageKind::ToolResult, ""), ["    (no output)"]);
    }

    #[test]
    fn ends_never_pass_the_width() {
        for width in 0..40 {
            let row = ends(
                vec![
                    span("left side", Style::Plain),
                    span(" and more", Style::Dim),
                ],
                span("right", Style::Dim),
                width,
            );
            let used: usize = row.iter().map(|span| span.text.width()).sum();
            assert!(used <= width, "{width}: {row:?}");
        }
    }
}
