//! Functions for texts, with the behavior of Go.

use std::fmt::Write;

use super::value::{Value, format_double};
use super::{Failure, Meter};

/// The position of a part in characters, from a start.
pub(super) fn find(text: &str, part: &str, start: usize) -> Option<usize> {
    let Some((offset, _)) = text.char_indices().nth(start) else {
        // The empty text is found at the end.
        return part.is_empty().then(|| text.chars().count());
    };
    let found = text[offset..].find(part)?;
    Some(start + text[offset..offset + found].chars().count())
}

/// The last position of a part that does not begin after `last`.
pub(super) fn find_last(text: &str, part: &str, last: Option<usize>) -> Option<usize> {
    let count = text.chars().count();
    if part.is_empty() {
        return Some(last.map_or(count, |last| last.min(count)));
    }
    let end = match last {
        None => text.len(),
        Some(last) => {
            // Beyond the end, nothing is found.
            let (offset, _) = text.char_indices().nth(last)?;
            let end = offset + part.len();
            (end..=text.len())
                .find(|end| text.is_char_boundary(*end))
                .unwrap_or(text.len())
        }
    };
    let mut candidates = text[..end].rmatch_indices(part);
    candidates.find_map(|(offset, _)| {
        let index = text[..offset].chars().count();
        last.is_none_or(|last| index <= last).then_some(index)
    })
}

/// Split a text into at most as many parts as the limit says.
pub(super) fn split(text: &str, separator: &str, limit: usize) -> Vec<String> {
    match limit {
        0 => Vec::new(),
        // Go returns each character.
        _ if separator.is_empty() => {
            let mut characters = text.chars();
            let first = characters.by_ref().take(limit - 1);
            let mut parts: Vec<_> = first.map(String::from).collect();
            let rest = characters.as_str();
            if !rest.is_empty() {
                parts.push(rest.to_owned());
            }
            parts
        }
        limit => text.splitn(limit, separator).map(str::to_owned).collect(),
    }
}

/// A text in quotes, in which special characters are written with a backslash.
pub(super) fn quote(text: &str) -> String {
    let mut quoted = String::from("\"");
    for character in text.chars() {
        match character {
            '\u{7}' => quoted += "\\a",
            '\u{8}' => quoted += "\\b",
            '\u{c}' => quoted += "\\f",
            '\n' => quoted += "\\n",
            '\r' => quoted += "\\r",
            '\t' => quoted += "\\t",
            '\u{b}' => quoted += "\\v",
            '\\' => quoted += "\\\\",
            '"' => quoted += "\\\"",
            other => quoted.push(other),
        }
    }
    quoted + "\""
}

/// Decode characters like `%20`. `None` if a number is missing.
pub(super) fn unescape(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digits = std::str::from_utf8(rest.get(..2)?).ok()?;
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        rest = &rest[2..];
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Replace clauses like `%s` and `%.2f` by values.
pub(super) fn format(meter: &mut Meter, text: &str, values: &[Value]) -> Result<String, Failure> {
    let mut result = String::new();
    let mut values = values.iter();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '%' {
            result.push(character);
            continue;
        }
        if characters.next_if_eq(&'%').is_some() {
            result.push('%');
            continue;
        }
        let mut precision = None;
        if characters.next_if_eq(&'.').is_some() {
            let mut digits = String::new();
            while let Some(digit) = characters.next_if(char::is_ascii_digit) {
                digits.push(digit);
            }
            // The precision decides how long the text becomes.
            let value = digits.parse().ok().filter(|precision| *precision <= 1000);
            precision = Some(
                value.ok_or_else(|| Failure::new("error during formatting: invalid precision"))?,
            );
        }
        let clause = characters.next();
        let clause = clause
            .ok_or_else(|| Failure::new("error during formatting: unexpected end of string"))?;
        let value = values
            .next()
            .ok_or_else(|| Failure::new("error during formatting: missing argument"))?;
        let before = result.len();
        insert(meter, &mut result, clause, precision, value)?;
        meter.charge((result.len() - before) as u64 / 10)?;
    }
    Ok(result)
}

fn insert(
    meter: &mut Meter,
    result: &mut String,
    clause: char,
    precision: Option<usize>,
    value: &Value,
) -> Result<(), Failure> {
    let wrong = || {
        let kind = value.type_name();
        Failure::new(format!(
            "error during formatting: no such overload: %{clause} cannot be used on {kind}"
        ))
    };
    #[expect(clippy::cast_precision_loss, reason = "rounding is expected")]
    let double = || match value {
        Value::Double(value) => Ok(*value),
        Value::Int(value) => Ok(*value as f64),
        Value::Uint(value) => Ok(*value as f64),
        _ => Err(wrong()),
    };
    // The absolute value, because the sign comes before the digits.
    let integer = || match value {
        Value::Int(value) => Ok((if *value < 0 { "-" } else { "" }, value.unsigned_abs())),
        Value::Uint(value) => Ok(("", *value)),
        Value::Bool(value) if clause == 'b' => Ok(("", u64::from(*value))),
        _ => Err(wrong()),
    };
    // Writing to a text cannot fail.
    let _ = match clause {
        's' => return describe(meter, result, value),
        'd' => match value {
            Value::Double(value) if !value.is_finite() => {
                write!(result, "{}", format_double(*value))
            }
            _ => {
                let (sign, number) = integer()?;
                write!(result, "{sign}{number}")
            }
        },
        'b' => {
            let (sign, number) = integer()?;
            write!(result, "{sign}{number:b}")
        }
        'o' => {
            let (sign, number) = integer()?;
            write!(result, "{sign}{number:o}")
        }
        'x' | 'X' => {
            let text = match value {
                Value::Text(text, _) => hexadecimal(text.as_bytes()),
                Value::Bytes(bytes) => hexadecimal(bytes),
                _ => {
                    let (sign, number) = integer()?;
                    format!("{sign}{number:x}")
                }
            };
            *result += &if clause == 'x' {
                text
            } else {
                text.to_uppercase()
            };
            Ok(())
        }
        'f' => {
            let value = double()?;
            if value.is_finite() {
                write!(result, "{value:.*}", precision.unwrap_or(6))
            } else {
                write!(result, "{}", format_double(value).trim_start_matches('+'))
            }
        }
        'e' => {
            let text = format!("{:.*e}", precision.unwrap_or(6), double()?);
            let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
            let exponent: i32 = exponent.parse().unwrap_or(0);
            let sign = if exponent < 0 { '-' } else { '+' };
            write!(result, "{digits}e{sign}{:02}", exponent.abs())
        }
        _ => {
            let message = format!(
                "error during formatting: unrecognized formatting clause {:?}",
                clause.to_string()
            );
            return Err(Failure::new(message));
        }
    };
    Ok(())
}

fn hexadecimal(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn describe(meter: &mut Meter, result: &mut String, value: &Value) -> Result<(), Failure> {
    meter.charge(value.size() / 10)?;
    match value {
        Value::Null => *result += "null",
        Value::List(list) => {
            result.push('[');
            for (index, item) in list.items.iter().enumerate() {
                if index > 0 {
                    *result += ", ";
                }
                describe(meter, result, item)?;
            }
            result.push(']');
        }
        Value::Map(entries) => {
            result.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    *result += ", ";
                }
                describe(meter, result, &key.value())?;
                *result += ": ";
                describe(meter, result, item)?;
            }
            result.push('}');
        }
        other => match other.convert_to_text() {
            Some(text) => *result += &text,
            None => {
                let kind = other.type_name();
                return Err(Failure::new(format!(
                    "error during formatting: string clause can only be used on strings, bools, \
                     bytes, ints, doubles, maps, lists, types, durations, and timestamps, was \
                     given {kind}"
                )));
            }
        },
    }
    Ok(())
}
