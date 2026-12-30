//! Converts YAML to JSON, for the bodies of server-side applies and for kubeconfigs, and JSON to YAML
//! for exports.

use saphyr_parser::{Event, Parser, ScalarStyle};
use serde_json::{Map, Value};

use crate::datastore::MAX_DEPTH;

/// A list or map that is not complete yet.
enum Open {
    List(Vec<Value>),
    /// The key is set while its value is missing.
    Map(Map<String, Value>, Option<String>),
}

/// Convert one document. Aliases are refused, because a short text could stand for a huge document.
pub(crate) fn parse(text: &str) -> Result<Value, String> {
    let mut open: Vec<Open> = Vec::new();
    let mut result = None;
    for event in Parser::new_from_str(text) {
        let (event, span) = event.map_err(|error| error.to_string())?;
        let line = span.start.line();
        let fail = |detail: &str| Err(format!("line {line}: {detail}"));
        let value = match event {
            Event::SequenceStart(_, None) => {
                open.push(Open::List(Vec::new()));
                None
            }
            Event::MappingStart(_, None) => {
                open.push(Open::Map(Map::new(), None));
                None
            }
            Event::SequenceEnd | Event::MappingEnd => open.pop().map(|open| match open {
                Open::List(items) => items.into(),
                Open::Map(entries, _) => entries.into(),
            }),
            Event::Scalar(text, style, _, tag) => match tag {
                None if style == ScalarStyle::Plain => Some(plain(&text)),
                None => Some(text.into_owned().into()),
                Some(tag) if tag.is_yaml_core_schema() && tag.suffix == "str" => {
                    Some(text.into_owned().into())
                }
                Some(_) => return fail("tags are not supported"),
            },
            Event::SequenceStart(..) | Event::MappingStart(..) => {
                return fail("tags are not supported");
            }
            Event::Alias(_) => return fail("aliases are not supported"),
            Event::DocumentStart(_) if result.is_some() => {
                return fail("only one document is possible");
            }
            _ => None,
        };
        if open.len() > MAX_DEPTH {
            return fail("the document has too many levels");
        }
        let Some(value) = value else {
            continue;
        };
        match open.last_mut() {
            None => result = Some(value),
            Some(Open::List(items)) => items.push(value),
            Some(Open::Map(entries, key)) => match key.take() {
                Some(key) => {
                    if entries.contains_key(&key) {
                        return fail(&format!("key {key:?} already set in map"));
                    }
                    entries.insert(key, value);
                }
                None => {
                    *key = Some(match value {
                        Value::String(key) => key,
                        Value::Number(_) | Value::Bool(_) => value.to_string(),
                        _ => return fail("this cannot be a key"),
                    });
                }
            },
        }
    }
    result.ok_or_else(|| "the document is empty".to_owned())
}

/// The value of a text without quotes. Like upstream, this follows YAML 1.1 where users notice it:
/// file modes such as `0644` are octal, and `yes` and `on` are true.
fn plain(text: &str) -> Value {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => {
            return true.into();
        }
        "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => {
            return false.into();
        }
        _ => {}
    }
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if !digits.starts_with(|first: char| first.is_ascii_digit() || first == '.') {
        return text.into();
    }
    for (prefix, base) in [("0x", 16), ("0o", 8)] {
        if let Some(digits) = text.strip_prefix(prefix)
            && let Ok(number) = i64::from_str_radix(digits, base)
        {
            return number.into();
        }
    }
    if digits.len() > 1
        && digits.starts_with('0')
        && let Ok(number) = i64::from_str_radix(digits, 8)
    {
        let is_negative = text.starts_with('-');
        return if is_negative { -number } else { number }.into();
    }
    if let Ok(number) = text.parse::<i64>() {
        return number.into();
    }
    // Values without a form in JSON, such as infinity, remain texts.
    let number = text.parse::<f64>().ok();
    let number = number.and_then(serde_json::Number::from_f64);
    number.map_or_else(|| text.into(), Value::Number)
}

/// Write a value as a block of YAML that `kubectl` and this parser read back as the same value.
pub(crate) fn emit(value: &Value) -> String {
    let mut text = lines(value).join("\n");
    text.push('\n');
    text
}

/// The lines of a value. Lists in maps start at the column of their key, as in Kubernetes.
fn lines(value: &Value) -> Vec<String> {
    match value {
        Value::Object(map) if !map.is_empty() => {
            let mut out = Vec::new();
            for (key, value) in map {
                let key = scalar(key);
                match value {
                    Value::Object(inner) if !inner.is_empty() => {
                        out.push(format!("{key}:"));
                        out.extend(indent(lines(value), "  ", "  "));
                    }
                    Value::Array(inner) if !inner.is_empty() => {
                        out.push(format!("{key}:"));
                        out.extend(lines(value));
                    }
                    _ => {
                        let mut value = lines(value).into_iter();
                        let first = value.next().unwrap_or_default();
                        out.push(format!("{key}: {first}"));
                        out.extend(indent(value.collect(), "  ", "  "));
                    }
                }
            }
            out
        }
        Value::Array(items) if !items.is_empty() => items
            .iter()
            .flat_map(|item| indent(lines(item), "- ", "  "))
            .collect(),
        Value::Object(_) => vec!["{}".to_owned()],
        Value::Array(_) => vec!["[]".to_owned()],
        Value::String(text) => match literal(text) {
            Some(block) => block,
            None => vec![scalar(text)],
        },
        other => vec![other.to_string()],
    }
}

/// Put a prefix before the first line and another before the rest. Empty lines stay empty.
fn indent(lines: Vec<String>, first: &str, rest: &str) -> Vec<String> {
    let prefix = |index: usize| if index == 0 { first } else { rest };
    lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| match line.is_empty() {
            true if index > 0 => line,
            _ => format!("{}{line}", prefix(index)),
        })
        .collect()
}

/// A text with several lines as a literal block, which keeps it readable, if YAML can keep it exact.
fn literal(text: &str) -> Option<Vec<String>> {
    let printable = text
        .chars()
        .all(|character| matches!(character, '\n' | '\t') || !is_special(character));
    if !text.contains('\n') || !printable || text.starts_with([' ', '\t', '\n']) {
        return None;
    }
    let body = text.trim_end_matches('\n');
    let chomping = match text.len() - body.len() {
        0 => "|-",
        1 => "|",
        _ => "|+",
    };
    let mut block = vec![chomping.to_owned()];
    block.extend(body.split('\n').map(str::to_owned));
    // Keep: the blank lines at the end are part of the text.
    block.extend((1..text.len() - body.len()).map(|_| String::new()));
    Some(block)
}

/// A text without quotes only if every reader takes it as that text. Others are quoted like JSON,
/// which YAML reads the same way.
fn scalar(text: &str) -> String {
    let mut characters = text.chars();
    let is_simple = characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_' || first == '/')
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '/' | '-')
        });
    // YAML 1.1 also reads y and n as true and false.
    let is_word = matches!(text, "y" | "Y" | "n" | "N") || plain(text) != text;
    if is_simple && !is_word {
        return text.to_owned();
    }
    let mut quoted = String::new();
    for character in Value::from(text).to_string().chars() {
        if is_special(character) {
            quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
        } else {
            quoted.push(character);
        }
    }
    quoted
}

/// Characters that some readers of YAML refuse, or take as the end of a line: control characters,
/// the line and paragraph separators of Unicode, and the byte order mark.
fn is_special(character: char) -> bool {
    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;

    #[test]
    fn some_values_follow_the_older_version_of_yaml() {
        let text = "[0644, -010, 0, 089, 0o17, yes, Off, y, '0644', 1e3]";
        let expected = json!([420, -8, 0, 89, 15, true, false, "y", "0644", 1000.0]);
        assert_eq!(parse(text), Ok(expected));
    }

    #[test]
    fn documents_become_json() {
        let text = "\
# A comment
---
apiVersion: v1
metadata:
  name: web
  labels: {a: \"1\", 'b': on call,}
spec:
  replicas: 3
  command: [sh, -c, 'echo ''hi''']
  ports:
  - port: 0x50
    ratio: 1.5
  - {port: 81}
  empty:
  none: ~
  script: |
    one
    two
  1: x
  time: 2026-01-01
  size: 1Gi
  text: !!str 5
";
        assert_eq!(
            parse(text).expect("valid"),
            json!({
                "apiVersion": "v1",
                "metadata": {"name": "web", "labels": {"a": "1", "b": "on call"}},
                "spec": {
                    "replicas": 3,
                    "command": ["sh", "-c", "echo 'hi'"],
                    "ports": [{"port": 80, "ratio": 1.5}, {"port": 81}],
                    "empty": null,
                    "none": null,
                    "script": "one\ntwo\n",
                    "1": "x",
                    "time": "2026-01-01",
                    "size": "1Gi",
                    "text": "5",
                },
            })
        );
    }

    #[test]
    fn dangerous_documents_are_refused_quickly() {
        let start = Instant::now();
        let many = |text: &str| text.repeat(3 * 1024 * 1024 / text.len());
        for text in [
            "a: &a [1]\nb: *a".to_owned(),
            "a: 1\na: 2".to_owned(),
            "--- 1\n--- 2".to_owned(),
            "a: !!binary aGk=".to_owned(),
            "[1]: a".to_owned(),
            "a: b: c".to_owned(),
            "\"open".to_owned(),
            String::new(),
            many("["),
            many("- "),
            many("? "),
            many("{a: "),
            many("a: &a "),
        ] {
            let result = parse(&text);
            assert!(
                result.is_err(),
                "{} {result:?}",
                &text[..text.len().min(20)]
            );
        }
        // Long, but valid.
        for text in [many("- a\n"), many("a "), format!("a: \"{}\"", many("b "))] {
            assert!(parse(&text).is_ok(), "{}", &text[..10]);
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn emitted_values_read_back_the_same() {
        let value = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "web", "labels": {"app": "web", "tier": "1"}, "annotations": {}},
            "spec": {
                "replicas": 3,
                "ratio": 1.5,
                "paused": false,
                "missing": null,
                "list": [],
                "words": ["yes", "no", "on", "off", "y", "N", "null", "~", "true", "0644", "1e3",
                    "1_000", "1:20", ".inf", "-", "- a", "a: b", "#x", "x #y", "", " ", "@a",
                    "'q'", "\"d\"", "tab\there", "ü", "a/b.c-d_e", "*", "&", "!", "%", "<<",
                    "=", "?", "|", ">", "{", "[", ",", "\u{7}", "\r\n", "\u{85}", "\u{7f}",
                    "\u{9f}", "\u{feff}x", "a\u{2028}b", "a\u{2029}b"],
                "separator": "a\u{2028}b\nc\n",
                "nested": [[1, 2], [], [{"a": {"b": [{"c": "d"}]}}], {}],
                "script": "#!/bin/sh\necho hi\n\n  indented\nlast\n",
                "noEnd": "one\ntwo",
                "blankEnd": "one\n\n\n",
                "leading": " one\ntwo\n",
                "onlyNewlines": "\n\n",
                "carriage": "one\r\ntwo\n",
                "list of maps": [{"name": "a", "value": "1"}, {"name": "b", "script": "x\ny\n"}],
                "keys": {"yes": 1, "1": 2, "a b": 3, "": 4}
            }
        });
        let text = emit(&value);
        let back = parse(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
        for (key, expected) in value["spec"].as_object().into_iter().flatten() {
            assert_eq!(&back["spec"][key], expected, "{key} in\n{text}");
        }
        assert_eq!(back, value);
        assert!(
            text.contains("  script: |\n    #!/bin/sh\n    echo hi\n\n      indented\n"),
            "{text}"
        );
        assert!(text.contains("\n  - name: a\n    value: \"1\"\n"), "{text}");
        assert!(text.contains("\n  - \"yes\"\n"), "{text}");
        // Other readers take these as line breaks, or refuse them.
        let special = [
            '\u{85}', '\u{7f}', '\u{9f}', '\u{feff}', '\u{2028}', '\u{2029}', '\u{7}',
        ];
        assert!(!text.contains(special), "{text}");
    }
}
