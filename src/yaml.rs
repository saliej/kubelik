//! Converts YAML to JSON, for the bodies of server-side applies and for kubeconfigs.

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
}
