//! Small pieces of JavaScript string behaviour that Rust's std does differently.

/// What JS `String.prototype.trim` and the regex `\s` treat as whitespace:
/// the Unicode `White_Space` characters plus U+FEFF (BOM), minus U+0085 (NEL).
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// JS `text.trim()`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// JS `text.length`: UTF-16 code units.
pub fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_follows_javascript_not_rust() {
        assert_eq!(js_trim("\u{FEFF} a b\t\n\u{00A0}\u{2028}\u{3000}"), "a b");
        assert_eq!(js_trim("\u{0085}a\u{0085}"), "\u{0085}a\u{0085}");
        assert_eq!(js_trim("\u{180E}a"), "\u{180E}a");
        assert_eq!(js_trim(""), "");
    }

    #[test]
    fn length_counts_utf16_units() {
        assert_eq!(js_length("žák"), 3);
        assert_eq!(js_length("😀"), 2);
    }
}
