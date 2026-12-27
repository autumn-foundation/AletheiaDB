use super::{printable, quoted, token};
use proptest::prelude::*;

#[test]
fn a_plain_name_stays_as_it_is() {
    for text in [
        "Person",
        "hr-system",
        "csv-import:2026-06",
        "a@b.c/d",
        "Größe",
    ] {
        assert_eq!(token(text), text);
    }
}

#[test]
fn text_that_could_end_the_token_is_quoted() {
    assert_eq!(token(""), r#""""#);
    assert_eq!(token("a, principal=b"), r#""a, principal=b""#);
    assert_eq!(token("[REDACTED]"), r#""[REDACTED]""#);
    assert_eq!(token("a\nb"), r#""a\nb""#);
    assert_eq!(quoted(r#"a" b\"#), r#""a\" b\\""#);
}

#[test]
fn printable_keeps_quotes_and_escapes_controls() {
    assert_eq!(
        printable("unknown field `\u{1b}[2K\n`, expected \"a\\b\""),
        "unknown field `\\u{1b}[2K\\n`, expected \"a\\b\""
    );
}

proptest! {
    /// No text breaks the line it is printed on, and a token is either plain
    /// or one quoted string.
    #[test]
    fn output_stays_on_one_line(text in any::<String>()) {
        for out in [token(&text).into_owned(), quoted(&text), printable(&text)] {
            prop_assert!(!out.chars().any(breaks_the_line));
        }
        let token = token(&text);
        if token != text {
            prop_assert_eq!(unquote(&token), Some(text));
        }
    }
}

/// Whether `c` can start a line or change how a terminal shows the line.
fn breaks_the_line(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The text inside a quoted token, or `None` if a quote ends it early.
fn unquote(token: &str) -> Option<String> {
    let inner = token.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '0' => out.push('\0'),
                'u' => {
                    let hex: String = chars.by_ref().skip(1).take_while(|c| *c != '}').collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    Some(out)
}
