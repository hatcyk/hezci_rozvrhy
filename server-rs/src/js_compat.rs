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

/// JS `text.slice(0, max_units)`: the first `max_units` UTF-16 code units. Where the cut
/// splits a surrogate pair, JS keeps the lone high surrogate, which Firestore, `JSON` writers
/// and the log turn into U+FFFD; here it is U+FFFD directly (one unit, so the result never
/// exceeds the limit).
pub fn js_slice(text: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        let width = c.len_utf16();
        if units + width > max_units {
            if units < max_units {
                out.push('\u{FFFD}');
            }
            break;
        }
        units += width;
        out.push(c);
    }
    out
}

/// JavaScript `Number(text)`; None for NaN. Trims JS white space, reads `0x`/`0o`/`0b`
/// literals of any length (a hex value beyond u64 is a huge number, not NaN), `Infinity`,
/// and decimals; the words `inf`/`nan` that Rust's parser knows are NaN in JS. "" is 0.
pub fn js_number(text: &str) -> Option<f64> {
    let text = js_trim(text);
    if text.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if text.get(..2).is_some_and(|p| p.eq_ignore_ascii_case(prefix)) {
            let digits = &text[2..];
            if digits.is_empty() {
                return None;
            }
            return digits.chars().try_fold(0.0f64, |value, c| Some(value * f64::from(radix) + f64::from(c.to_digit(radix)?)));
        }
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned.starts_with(|c: char| c.is_ascii_alphabetic()) && unsigned != "Infinity" {
        return None;
    }
    text.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_counts_utf16_units_and_marks_a_cut_pair() {
        assert_eq!(js_slice("abc", 2), "ab");
        assert_eq!(js_slice("abc", 5), "abc");
        assert_eq!(js_slice("😀😀", 4), "😀😀");
        assert_eq!(js_slice("😀😀", 3), "😀\u{FFFD}");
        assert_eq!(js_slice("a😀", 1), "a");
        assert_eq!(js_slice("😀", 0), "");
        assert_eq!(js_length(&js_slice(&format!("{}😀", "a".repeat(499)), 500)), 500);
    }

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
