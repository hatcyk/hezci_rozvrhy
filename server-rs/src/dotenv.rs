//! `.env` read exactly as Node's dotenv 17 reads it (`require('dotenv').config()`).
//!
//! The file on the server was written for the Node server and is shared with it, so the same
//! bytes must give the same values here: a password that the two readers split differently
//! would only show as a failed login after the switch. Port of `parse` and `populate` of
//! `dotenv/lib/main.js`; `tests/fixtures/dotenv-cases.json` holds what the real package reads
//! (`tools/dotenv-cases.js` writes it, `test/dotenv-cases.test.js` keeps it true).
//!
//! Known limits, both refused instead of read differently:
//! - U+2028 / U+2029: JavaScript's `^`, `$` and `.` treat them as line ends, the regex here
//!   does not ([`parse`] returns `Err`).
//! - `__proto__` as a key is dropped, as assigning it to a JavaScript object stores nothing.

use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashMap;
use std::path::Path;

/// JavaScript's `\s` (and what `String.prototype.trim` removes): Rust's `\s` has U+0085 and
/// lacks U+FEFF, the byte order mark some editors put at the start of a file.
const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// dotenv's `LINE`, after `\r\n?` became `\n`:
/// `/(?:^|^)\s*(?:export\s+)?([\w.-]+)(?:\s*=\s*?|:\s+?)(\s*'(?:\\'|[^'])*'|\s*"(?:\\"|[^"])*"|\s*`(?:\\`|[^`])*`|[^#\r\n]+)?\s*(?:#.*)?(?:$|$)/mg`
static LINE: Lazy<Regex> = Lazy::new(|| {
    let s = JS_SPACE;
    Regex::new(&format!(
        "(?m)^{s}*(?:export{s}+)?([A-Za-z0-9_.-]+)(?:{s}*={s}*?|:{s}+?)\
         ({s}*'(?:\\\\'|[^'])*'|{s}*\"(?:\\\\\"|[^\"])*\"|{s}*`(?:\\\\`|[^`])*`|[^#\\r\\n]+)?\
         {s}*(?:#[^\\n]*)?$"
    ))
    .expect("the pattern of dotenv's LINE")
});

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// `value.replace(/^(['"`])([\s\S]*)\1$/mg, '$2')`: at a line start, a quote and the last same
/// quote that ends a line are removed; what is between stays, further matches follow it.
fn strip_quotes(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let line_end = |i: usize| i == chars.len() || chars[i] == '\n';
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < chars.len() {
        let at_line_start = i == 0 || chars[i - 1] == '\n';
        let quote = chars[i];
        if at_line_start && matches!(quote, '\'' | '"' | '`') {
            // greedy `[\s\S]*`: the last closing quote wins
            let close = (i + 1..chars.len()).rev().find(|&e| chars[e] == quote && line_end(e + 1));
            if let Some(close) = close {
                out.extend(&chars[i + 1..close]);
                i = close + 1;
                continue;
            }
        }
        out.push(quote);
        i += 1;
    }
    out
}

/// `dotenv.parse(src)`: the pairs in the order of their first appearance, a repeated key keeps
/// its place and takes the last value (as the keys of the JavaScript object).
pub fn parse(src: &str) -> Result<Vec<(String, String)>, String> {
    if src.contains(['\u{2028}', '\u{2029}']) {
        return Err("it contains U+2028 or U+2029 (a line or paragraph separator), which Node's dotenv \
                    splits differently: remove the character"
            .to_string());
    }
    let lines = src.replace("\r\n", "\n").replace('\r', "\n");
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for captures in LINE.captures_iter(&lines) {
        let key = &captures[1];
        let raw = captures.get(2).map_or("", |m| m.as_str());
        let trimmed = raw.trim_matches(is_js_space);
        let double_quoted = trimmed.starts_with('"');
        let mut value = strip_quotes(trimmed);
        if double_quoted {
            value = value.replace("\\n", "\n").replace("\\r", "\r");
        }
        if key == "__proto__" {
            continue;
        }
        match index.get(key) {
            Some(&at) => pairs[at].1 = value,
            None => {
                index.insert(key.to_string(), pairs.len());
                pairs.push((key.to_string(), value));
            }
        }
    }
    Ok(pairs)
}

/// `populate(process.env, parsed)` without `override`: a variable that is already set, even to
/// the empty string, keeps its value. A value ends at its first NUL, as `setenv` would cut it.
pub fn populate(env: &mut HashMap<String, String>, parsed: Vec<(String, String)>) {
    for (key, value) in parsed {
        let value = match value.find('\0') {
            Some(nul) => value[..nul].to_string(),
            None => value,
        };
        env.entry(key).or_insert(value);
    }
}

/// The environment the configuration is read from: the process environment, plus the variables
/// of `path` that it does not set. A missing file is not an error (dotenv only logs it); a file
/// that cannot be read like Node would read it is, and the caller must not start on half of it.
pub fn environment_with_file(path: &Path) -> Result<HashMap<String, String>, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(env),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    // `fs.readFileSync(path, { encoding: 'utf8' })`: invalid bytes become U+FFFD
    let parsed = parse(&String::from_utf8_lossy(&bytes)).map_err(|reason| format!("{}: {reason}", path.display()))?;
    populate(&mut env, parsed);
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(src: &str) -> Vec<(String, String)> {
        parse(src).expect("parse")
    }

    fn one(src: &str) -> String {
        let pairs = read(src);
        assert_eq!(pairs.len(), 1, "{src:?} -> {pairs:?}");
        pairs[0].1.clone()
    }

    #[test]
    fn plain_quoted_and_commented_values() {
        assert_eq!(one("A=1"), "1");
        assert_eq!(one("A = spaced value  "), "spaced value");
        assert_eq!(one("export A=1"), "1");
        assert_eq!(one("A: yaml"), "yaml");
        assert_eq!(one("A="), "");
        assert_eq!(one("A=x # comment"), "x");
        assert_eq!(one("A=x#y"), "x", "a bare value ends at any #");
        assert_eq!(one("A='#x y' # comment"), "#x y", "the password that starts with #");
        assert_eq!(one("A=\"#x\""), "#x");
        assert_eq!(one("A=`it's \"x\"`"), "it's \"x\"");
        assert_eq!(read("# only a comment\n\n"), vec![]);
    }

    #[test]
    fn only_double_quotes_expand_newlines_and_nothing_expands_variables() {
        assert_eq!(one(r#"A="a\nb\rc""#), "a\nb\rc");
        assert_eq!(one(r"A='a\nb'"), r"a\nb");
        assert_eq!(one(r"A=a\nb"), r"a\nb");
        assert_eq!(one("A=$HOME ${HOME}"), "$HOME ${HOME}");
        assert_eq!(one("A=\"$HOME\""), "$HOME");
        assert_eq!(one(r#"A="a\\nb""#), "a\\\nb", "the second backslash and n are the escape");
        assert_eq!(one(r#"A="say \"hi\"""#), r#"say \"hi\""#, "escaped quotes keep their backslash");
    }

    #[test]
    fn quoted_values_may_span_lines_and_unclosed_quotes_stay() {
        assert_eq!(one("A=\"line 1\nline 2\""), "line 1\nline 2");
        assert_eq!(one("A='x"), "'x");
        assert_eq!(one("A='a' x 'b'"), "a' x 'b", "the first and the last quote go");
        assert_eq!(read("A=\"x\nB=2"), vec![("A".into(), "\"x".into()), ("B".into(), "2".into())]);
    }

    #[test]
    fn line_ends_byte_order_mark_and_repeated_keys() {
        let expected = vec![("A".to_string(), "1".to_string()), ("B".to_string(), "2".to_string())];
        assert_eq!(read("A=1\r\nB=2\r\n"), expected);
        assert_eq!(read("A=1\rB=2"), expected);
        assert_eq!(read("\u{FEFF}A=1\nB=2"), expected);
        assert_eq!(read("A=0\nB=2\nA=1"), expected, "the last value, at the first place");
        assert_eq!(read("__proto__=x\nA=1\nB=2"), expected);
        assert_eq!(read("A.b-c_9=1"), vec![("A.b-c_9".to_string(), "1".to_string())]);
        assert_eq!(read("É=1\nA=1\nB=2"), expected, "keys are ASCII word characters, dots and dashes");
    }

    #[test]
    fn separators_javascript_splits_lines_at_are_refused() {
        for src in ["A=1\u{2028}B=2", "A=1 # c\u{2029}B=2"] {
            let reason = parse(src).unwrap_err();
            assert!(reason.contains("U+2028"), "{reason}");
            assert!(!reason.contains("A=1"), "no content in the message: {reason}");
        }
    }

    #[test]
    fn a_set_variable_wins_and_values_end_at_nul() {
        let mut env = HashMap::from([("SET".to_string(), "env".to_string()), ("EMPTY".to_string(), String::new())]);
        populate(
            &mut env,
            vec![
                ("SET".to_string(), "file".to_string()),
                ("EMPTY".to_string(), "file".to_string()),
                ("NEW".to_string(), "file".to_string()),
                ("NUL".to_string(), "a\0b".to_string()),
            ],
        );
        assert_eq!(env["SET"], "env");
        assert_eq!(env["EMPTY"], "", "set to nothing is still set");
        assert_eq!(env["NEW"], "file");
        assert_eq!(env["NUL"], "a");
    }

    #[test]
    fn a_missing_file_is_the_plain_environment_and_a_directory_is_an_error() {
        let dir = std::env::temp_dir().join(format!("dotenv-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = environment_with_file(&dir.join("absent.env")).unwrap();
        assert_eq!(missing.get("PATH"), std::env::var("PATH").ok().as_ref());
        assert!(environment_with_file(&dir).is_err(), "a directory cannot be read");

        let file = dir.join("x.env");
        std::fs::write(&file, b"DOTENV_TEST_ONLY_KEY='v \xff'\nPATH=from-file\n").unwrap();
        let env = environment_with_file(&file).unwrap();
        assert_eq!(env["DOTENV_TEST_ONLY_KEY"], "v \u{FFFD}", "an invalid byte is U+FFFD as in Node");
        assert_ne!(env["PATH"], "from-file");

        std::fs::write(&file, "A=1\u{2028}").unwrap();
        let error = environment_with_file(&file).unwrap_err();
        assert!(error.contains("x.env") && error.contains("U+2028"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
