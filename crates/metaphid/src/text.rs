/// The start of `text`, at most `max` bytes, cut where a character ends.
pub fn head(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// The end of `text`, at most `max` bytes, cut where a character starts.
pub fn tail(text: &str, max: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(max))..]
}

/// `text` on one line: each run of newlines and the blanks around it is one space.
pub fn flat(text: &str) -> String {
    if !text.contains(['\n', '\r']) {
        return text.to_owned();
    }
    let lines: Vec<&str> = text
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_fall_between_characters() {
        assert_eq!(head("aéb", 2), "a");
        assert_eq!(head("aéb", 3), "aé");
        assert_eq!(tail("aéb", 2), "b");
        assert_eq!(tail("aéb", 9), "aéb");
    }

    #[test]
    fn flat_joins_lines() {
        assert_eq!(flat("a \r\n\n  b\nc"), "a b c");
    }
}
