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
pub(super) fn unescape(text: &str) -> Option<Vec<u8>> {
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
    Some(bytes)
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
            precision = Some(value.ok_or_else(|| {
                Failure::new("could not parse formatting clause: invalid precision")
            })?);
        }
        let clause = characters.next();
        let clause = clause.ok_or_else(|| Failure::new("unexpected end of string"))?;
        let value = values
            .next()
            .ok_or_else(|| Failure::new("index out of range"))?;
        let before = result.len();
        insert(meter, &mut result, clause, precision, value)?;
        meter.charge((result.len() - before) as u64 / 10)?;
    }
    Ok(result)
}

/// Like the first version of `format` in cel-go, which Kubernetes uses with the locale `en_US`.
fn insert(
    meter: &mut Meter,
    result: &mut String,
    clause: char,
    precision: Option<usize>,
    value: &Value,
) -> Result<(), Failure> {
    let wrong = |allowed: &str| {
        let kind = value.type_name();
        Failure::new(format!(
            "error during formatting: {allowed}, was given {kind}"
        ))
    };
    let double = |name: &str| match value {
        Value::Double(value) => Ok(*value),
        Value::Text(text, _) => match &**text {
            "NaN" => Ok(f64::NAN),
            "Infinity" => Ok(f64::INFINITY),
            "-Infinity" => Ok(f64::NEG_INFINITY),
            _ => Err(wrong(&format!("{name} clause can only be used on doubles"))),
        },
        _ => Err(wrong(&format!("{name} clause can only be used on doubles"))),
    };
    // The absolute value, because the sign comes before the digits.
    let integer = |allowed: &str| match value {
        Value::Int(value) => Ok((if *value < 0 { "-" } else { "" }, value.unsigned_abs())),
        Value::Uint(value) => Ok(("", *value)),
        Value::Bool(value) if clause == 'b' => Ok(("", u64::from(*value))),
        _ => Err(wrong(allowed)),
    };
    // Writing to a text cannot fail.
    let _ = match clause {
        's' => return describe(meter, result, value, true),
        'd' => {
            let (sign, number) = integer("decimal clause can only be used on integers")?;
            write!(result, "{sign}{number}")
        }
        'b' => {
            let (sign, number) = integer("only integers and bools can be formatted as binary")?;
            write!(result, "{sign}{number:b}")
        }
        'o' => {
            let (sign, number) = integer("octal clause can only be used on integers")?;
            write!(result, "{sign}{number:o}")
        }
        'x' | 'X' => {
            let text = match value {
                Value::Text(text, _) => hexadecimal(text.as_bytes()),
                Value::Bytes(bytes) => hexadecimal(bytes),
                _ => {
                    let (sign, number) = integer(
                        "only integers, byte buffers, and strings can be formatted as hex",
                    )?;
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
            fixed(result, double("fixed-point")?, precision.unwrap_or(6));
            Ok(())
        }
        'e' => {
            scientific(result, double("scientific")?, precision.unwrap_or(6));
            Ok(())
        }
        _ => {
            return Err(Failure::new(format!(
                "could not parse formatting clause: unrecognized formatting clause {:?}",
                clause.to_string()
            )));
        }
    };
    Ok(())
}

/// Numbers without digits have the same signs in all clauses.
fn special(value: f64) -> Option<&'static str> {
    match value {
        _ if value.is_nan() => Some("NaN"),
        f64::INFINITY => Some("\u{221e}"),
        f64::NEG_INFINITY => Some("-\u{221e}"),
        _ => None,
    }
}

/// With commas between thousands.
fn fixed(result: &mut String, value: f64, precision: usize) {
    if let Some(text) = special(value) {
        *result += text;
        return;
    }
    let text = format!("{:.precision$}", value.abs());
    let whole = text.find('.').unwrap_or(text.len());
    if value.is_sign_negative() {
        result.push('-');
    }
    for (index, character) in text.char_indices() {
        if index > 0 && index < whole && (whole - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(character);
    }
}

/// Like `1.5 x 10^3`, with the characters for these signs.
fn scientific(result: &mut String, value: f64, precision: usize) {
    if let Some(text) = special(value) {
        *result += text;
        return;
    }
    let text = format!("{value:.precision$e}");
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    *result += digits;
    *result += "\u{202f}\u{d7}\u{202f}10";
    if exponent < 0 {
        result.push('\u{207b}');
    }
    let digits = [
        '\u{2070}', '\u{b9}', '\u{b2}', '\u{b3}', '\u{2074}', '\u{2075}', '\u{2076}', '\u{2077}',
        '\u{2078}', '\u{2079}',
    ];
    for digit in format!("{:02}", exponent.abs()).bytes() {
        result.push(digits[usize::from(digit - b'0')]);
    }
}

fn hexadecimal(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// Like `%q` in Go.
fn quote_like_go(result: &mut String, text: &str) {
    result.push('"');
    for character in text.chars() {
        let _ = match character {
            '"' | '\\' => write!(result, "\\{character}"),
            '\u{7}' => write!(result, "\\a"),
            '\u{8}' => write!(result, "\\b"),
            '\u{c}' => write!(result, "\\f"),
            '\n' => write!(result, "\\n"),
            '\r' => write!(result, "\\r"),
            '\t' => write!(result, "\\t"),
            '\u{b}' => write!(result, "\\v"),
            ' '..='~' => write!(result, "{character}"),
            '\0'..='\x7f' => write!(result, "\\x{:02x}", u32::from(character)),
            _ if is_printable(character) => write!(result, "{character}"),
            '\u{80}'..='\u{ffff}' => write!(result, "\\u{:04x}", u32::from(character)),
            _ => write!(result, "\\U{:08x}", u32::from(character)),
        };
    }
    result.push('"');
}

/// Whether a character that is not in ASCII is visible.
fn is_printable(character: char) -> bool {
    // Marks belong to a character before them.
    !format!("{:?}", format!("a{character}")).contains("\\u{")
}

/// Write a value, `outer` ones as text, and those inside of others as expressions.
fn describe(
    meter: &mut Meter,
    result: &mut String,
    value: &Value,
    outer: bool,
) -> Result<(), Failure> {
    meter.charge(value.size() / 10)?;
    match value {
        Value::Null => *result += "null",
        Value::List(list) => {
            result.push('[');
            for (index, item) in list.items.iter().enumerate() {
                if index > 0 {
                    *result += ", ";
                }
                describe(meter, result, item, false)?;
            }
            result.push(']');
        }
        Value::Map(entries) => {
            let mut texts = Vec::with_capacity(entries.len());
            for (key, item) in entries.iter() {
                let (mut name, mut text) = (String::new(), String::new());
                describe(meter, &mut name, &key.value(), false)?;
                describe(meter, &mut text, item, false)?;
                texts.push((name, text));
            }
            texts.sort_by(|(one, _), (other, _)| one.cmp(other));
            result.push('{');
            for (index, (name, text)) in texts.iter().enumerate() {
                if index > 0 {
                    *result += ", ";
                }
                let _ = write!(result, "{name}:{text}");
            }
            result.push('}');
        }
        Value::Double(value) if !outer => {
            let _ = if value.is_finite() {
                write!(result, "{value:.6}")
            } else {
                write!(result, "\"{}\"", format_double(*value))
            };
        }
        other => {
            let text = other.convert_to_text().ok_or_else(|| {
                let kind = other.type_name();
                Failure::new(format!(
                    "error during formatting: string clause can only be used on strings, bools, \
                     bytes, ints, doubles, maps, lists, types, durations, and timestamps, was \
                     given {kind}"
                ))
            })?;
            match other {
                Value::Text(..) if !outer => quote_like_go(result, &text),
                Value::Bytes(_) if !outer => {
                    result.push('b');
                    quote_like_go(result, &text);
                }
                Value::Timestamp(_) if !outer => {
                    let _ = write!(result, "timestamp(\"{text}\")");
                }
                Value::Duration(_) if !outer => {
                    let _ = write!(result, "duration(\"{text}\")");
                }
                _ => *result += &text,
            }
        }
    }
    Ok(())
}
