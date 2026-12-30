//! Regular expressions in the syntax of Go, which schemas use.

use regex::{Error, Regex, RegexBuilder};

/// Patterns can come from anybody who may create types.
const MAX_SIZE: usize = 4 * 1024 * 1024;

pub(crate) fn compile(pattern: &str) -> Result<Regex, Error> {
    let translated = translate(pattern);
    RegexBuilder::new(&translated).size_limit(MAX_SIZE).build()
}

/// Both syntaxes are almost the same. In Go, short classes only contain ASCII characters, and lists
/// of characters cannot contain other lists.
fn translate(pattern: &str) -> String {
    let mut result = String::with_capacity(pattern.len());
    let mut characters = pattern.chars().peekable();
    let mut is_in_list = false;
    // The first character of a list has no special meaning, except for `^`.
    let mut is_first = false;
    while let Some(character) = characters.next() {
        let was_first = std::mem::take(&mut is_first);
        match character {
            '\\' => {
                let next = characters.next().unwrap_or('\\');
                let class = match next {
                    'd' => "0-9",
                    'w' => "0-9A-Za-z_",
                    's' => "\\t\\n\\f\\r ",
                    'D' => "^0-9",
                    'W' => "^0-9A-Za-z_",
                    'S' => "^\\t\\n\\f\\r ",
                    'Q' if !is_in_list => {
                        let rest: String = characters.by_ref().collect();
                        let (text, rest) = rest.split_once("\\E").unwrap_or((&rest, ""));
                        result += &regex::escape(text);
                        return result + &translate(rest);
                    }
                    _ => {
                        result.push('\\');
                        result.push(next);
                        continue;
                    }
                };
                result += &format!("[{class}]");
            }
            '[' if !is_in_list => {
                result.push('[');
                is_in_list = true;
                is_first = true;
                if characters.next_if_eq(&'^').is_some() {
                    result.push('^');
                }
            }
            '[' if characters.peek() == Some(&':') => {
                // A name like [:alpha:].
                result.push('[');
                for next in characters.by_ref() {
                    result.push(next);
                    if next == ']' {
                        break;
                    }
                }
            }
            ']' if is_in_list && was_first => result += "\\]",
            ']' => {
                result.push(']');
                is_in_list = false;
            }
            // These have a meaning in lists of Rust when they are doubled.
            '[' | '&' | '~' if is_in_list => {
                result.push('\\');
                result.push(character);
            }
            other => result.push(other),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_have_the_meaning_of_go() {
        for (pattern, matching, other) in [
            ("^\\d+$", "12", "\u{0661}"),
            ("^[\\w.]+$", "a.b_1", "\u{00e4}"),
            ("^[\\D]$", "a", "1"),
            ("^[[a]+$", "[a", "b"),
            ("^[]a]+$", "]a", "b"),
            ("^[^]a]+$", "b", "]"),
            ("^[&&a]+$", "&a", "b"),
            ("^[[:digit:]x]+$", "1x", "y"),
            ("^\\Qa.b\\E+$", "a.bb", "axb"),
            ("^a\\/b\\-c$", "a/b-c", "a"),
            ("^(?i)abc$", "ABC", "x"),
            ("^[a-z0-9]([-a-z0-9]*[a-z0-9])?$", "a-b", "-a"),
        ] {
            let compiled = compile(pattern).expect(pattern);
            assert!(compiled.is_match(matching), "{pattern}");
            assert!(!compiled.is_match(other), "{pattern}");
        }
        assert!(compile("(").is_err());
        assert!(compile("a(?=b)").is_err());
    }
}
