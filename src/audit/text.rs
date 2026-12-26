//! Printing text that the report does not control.
//!
//! An artifact holds labels, property values and provenance that any writer
//! can store, and an unverified artifact holds what its sender chose. Printed
//! raw, a newline or a terminal escape in that text can imitate or hide lines
//! of the report. JSON output escapes text itself and needs none of this.

use std::borrow::Cow;

/// `text` as one unambiguous token of a report line.
///
/// A plain name stays as it is. Any other text is quoted and escaped, so it
/// cannot end the token, start a new line or reach the terminal as a control
/// sequence.
pub(super) fn token(text: &str) -> Cow<'_, str> {
    let plain = |c: char| c.is_alphanumeric() || "_-.:/@+".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(quoted(text))
    }
}

/// `text` in quotes, with quotes, backslashes and unprintable characters
/// escaped.
pub(super) fn quoted(text: &str) -> String {
    format!("{text:?}")
}

/// `text` with only its unprintable characters escaped, for a sentence that
/// quotes other text.
pub(super) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '"' | '\'' | '\\') {
            out.push(c);
        } else {
            out.extend(c.escape_debug());
        }
    }
    out
}

#[cfg(test)]
mod tests;
