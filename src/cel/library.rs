//! The functions of expressions, as far as they do not need the evaluator itself.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use regex::Regex;

use super::text;
use super::types::{Type, UNKNOWN};
use super::value::{Key, List, Value};
use super::{Failure, Meter};
use crate::api::{format, regular, validation};

/// What a call costs besides its arguments, in the units of upstream. The numbers are the positions
/// of arguments.
#[derive(Debug, Clone, Copy)]
pub(super) enum Cost {
    Fixed(u64),
    /// Going through a text this many times.
    Read(usize, u64),
    /// Going through the result.
    Written(u64),
    /// Going through both texts.
    Both,
    /// Each item of a list.
    Items(usize),
    /// Each item of a list, with its text.
    Contents(usize),
    /// Looking for one text in another.
    Search,
    /// Looking for a pattern in a text.
    Pattern,
    /// Going through the shorter one of both.
    Shorter,
}

/// The size of the pattern that formats are assumed to need.
const FORMAT_PATTERN: u64 = 128;

impl Cost {
    /// The cost for arguments and a result with these sizes. The second size is the one of the items.
    pub fn amount(self, arguments: &[(u64, u64)], result: u64) -> u64 {
        let size = |index: usize| arguments.get(index).map_or(1, |(size, _)| *size);
        match self {
            Self::Fixed(cost) => cost,
            Self::Read(index, times) => tenth(size(index).saturating_mul(times)),
            Self::Written(times) => tenth(result.saturating_mul(times)),
            Self::Both => tenth(size(0).saturating_add(size(1))),
            Self::Items(index) => size(index),
            Self::Contents(index) => {
                let item = arguments.get(index).map_or(1, |(_, item)| *item);
                size(index).saturating_mul(tenth(item).saturating_add(1))
            }
            Self::Search => tenth(size(0)).saturating_mul(tenth(size(1))),
            Self::Pattern => {
                let pattern = arguments.get(1).map_or(FORMAT_PATTERN, |(size, _)| *size);
                tenth(size(0).saturating_add(1)).saturating_mul(pattern.div_ceil(4))
            }
            Self::Shorter => tenth(size(0).min(size(1))),
        }
    }
}

fn tenth(size: u64) -> u64 {
    // Unknown sizes stay unknown.
    if size == UNKNOWN {
        size
    } else {
        size.div_ceil(10)
    }
}

type Run = fn(&mut Meter, &[Value]) -> Result<Value, Failure>;

/// One form of a function.
pub(super) struct Function {
    /// The object before the point comes first.
    pub parameters: Vec<Type>,
    pub result: Type,
    pub cost: Cost,
    pub run: Run,
}

/// Functions by their names. Those with an object before the point come second.
type Functions = HashMap<&'static str, [Vec<Function>; 2]>;

static FUNCTIONS: LazyLock<Functions> = LazyLock::new(|| {
    let mut functions = Functions::new();
    let all = [
        OPERATORS,
        BASIC,
        TIMES,
        TEXTS,
        LISTS,
        SETS,
        OPTIONALS,
        KUBERNETES,
        ADDRESSES,
        AUTHORIZATION,
    ];
    for (signature, cost, run) in all.into_iter().flatten().copied() {
        // A test makes sure that all of them can be read.
        if let Some((name, is_member, parameters, result)) = read_signature(signature) {
            functions.entry(name).or_default()[usize::from(is_member)].push(Function {
                parameters,
                result,
                cost,
                run,
            });
        }
    }
    functions
});

/// Read a signature like `string.contains(string): bool`.
fn read_signature(text: &'static str) -> Option<(&'static str, bool, Vec<Type>, Type)> {
    let (head, result) = text.rsplit_once(": ")?;
    let end = head.strip_suffix(')')?;
    // Types can have brackets as well, but not behind the last name.
    let (mut open, mut start) = (0, None);
    for (index, character) in end.char_indices().rev() {
        match character {
            ')' => open += 1,
            '(' if open == 0 => {
                start = Some(index);
                break;
            }
            '(' => open -= 1,
            _ => {}
        }
    }
    let (head, parameters) = (&end[..start?], &end[start? + 1..]);
    let (target, name) = match head.split_once('>') {
        Some((target, name)) if !target.is_empty() && !head.starts_with('_') => {
            (Some(Type::parse(target)?), name)
        }
        _ => (None, head),
    };
    let mut types: Vec<_> = target.into_iter().collect();
    let is_member = !types.is_empty();
    let (mut open, mut start) = (0, 0);
    for (index, character) in parameters.char_indices().chain([(parameters.len(), ',')]) {
        match character {
            '(' => open += 1,
            ')' => open -= 1,
            ',' if open == 0 && index > start => {
                types.push(Type::parse(&parameters[start..index])?);
                start = index + 1;
            }
            _ => {}
        }
    }
    Some((name, is_member, types, Type::parse(result)?))
}

/// All forms of a function.
pub(super) fn find(name: &str, is_member: bool) -> &'static [Function] {
    let forms = FUNCTIONS.get(name);
    forms.map_or(&[], |forms| &forms[usize::from(is_member)])
}

/// The size of the result of a function, if it follows from its arguments.
pub(super) fn result_size(name: &str, arguments: &[Type]) -> u64 {
    let size = |index: usize| arguments.get(index).map_or(0, Type::size);
    let item = |index: usize| match arguments.get(index) {
        Some(Type::List(item, _)) => item.kind.size(),
        _ => UNKNOWN,
    };
    match name {
        "_+_" => size(0).saturating_add(size(1)),
        "string" => match arguments.first() {
            Some(Type::Text(_) | Type::Bytes(_) | Type::Any(_)) => size(0),
            _ => 64,
        },
        "bytes" => size(0).saturating_mul(4),
        "jsonpatch.escapeKey" => size(0).saturating_mul(2),
        "strings.quote" => size(0).saturating_mul(2).saturating_add(2),
        "charAt" => 1,
        "replace" => {
            let count = size(0).saturating_add(1);
            size(0).saturating_add(count.saturating_mul(size(2)))
        }
        "join" => {
            let separators = size(0).saturating_sub(1).saturating_mul(size(1));
            size(0).saturating_mul(item(0)).saturating_add(separators)
        }
        "flatten" => size(0).saturating_mul(item(0)),
        "lowerAscii" | "upperAscii" | "substring" | "trim" | "split" | "find" | "findAll"
        | "slice" | "sort" | "reverse" | "distinct" | "dyn" => size(0),
        "getScheme" | "getHost" | "getHostname" | "getPort" | "getEscapedPath" => 2048,
        _ => UNKNOWN,
    }
}

fn wrong() -> Failure {
    Failure::new("no such overload")
}

fn integer(value: Option<i64>) -> Result<Value, Failure> {
    let value = value.map(Value::Int);
    value.ok_or_else(|| Failure::new("integer overflow"))
}

fn unsigned(value: Option<u64>) -> Result<Value, Failure> {
    let value = value.map(Value::Uint);
    value.ok_or_else(|| Failure::new("unsigned integer overflow"))
}

fn duration(value: Option<SignedDuration>) -> Result<Value, Failure> {
    // Upstream counts nanoseconds with 64 bits.
    let value = value.filter(|value| i64::try_from(value.as_nanos()).is_ok());
    let value = value.map(Value::Duration);
    value.ok_or_else(|| Failure::new("duration out of range"))
}

fn time(value: Result<Timestamp, jiff::Error>) -> Result<Value, Failure> {
    let value = value.map(Value::Timestamp);
    value.map_err(|_| Failure::new("timestamp out of range"))
}

fn add(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    use Value::{Bytes, Double, Duration, Int, Text, Timestamp, Uint};
    match arguments {
        [Int(one), Int(other)] => integer(one.checked_add(*other)),
        [Uint(one), Uint(other)] => unsigned(one.checked_add(*other)),
        [Double(one), Double(other)] => Ok(Double(one + other)),
        [Text(one, count), Text(other, other_count)] => {
            Ok(Text(format!("{one}{other}").into(), count + other_count))
        }
        [Bytes(one), Bytes(other)] => Ok(Bytes([&one[..], &other[..]].concat().into())),
        [Value::List(one), Value::List(other)] => {
            // Upstream does not copy them, so that this costs nothing there.
            meter.charge((one.items.len() + other.items.len()) as u64 / 10)?;
            let mut compared = 0;
            let joined = one.join(other, &mut compared);
            meter.charge(compared / 10)?;
            Ok(Value::List(Arc::new(joined)))
        }
        [Duration(one), Duration(other)] => duration(one.checked_add(*other)),
        [Timestamp(start), Duration(length)] | [Duration(length), Timestamp(start)] => {
            time(start.checked_add(*length))
        }
        _ => Err(wrong()),
    }
}

fn subtract(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    use Value::{Double, Duration, Int, Timestamp, Uint};
    match arguments {
        [Int(one), Int(other)] => integer(one.checked_sub(*other)),
        [Uint(one), Uint(other)] => unsigned(one.checked_sub(*other)),
        [Double(one), Double(other)] => Ok(Double(one - other)),
        [Duration(one), Duration(other)] => duration(one.checked_sub(*other)),
        [Timestamp(start), Duration(length)] => time(start.checked_sub(*length)),
        [Timestamp(end), Timestamp(start)] => duration(Some(end.duration_since(*start))),
        _ => Err(wrong()),
    }
}

fn multiply(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Int(one), Value::Int(other)] => integer(one.checked_mul(*other)),
        [Value::Uint(one), Value::Uint(other)] => unsigned(one.checked_mul(*other)),
        [Value::Double(one), Value::Double(other)] => Ok(Value::Double(one * other)),
        _ => Err(wrong()),
    }
}

fn divide(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [_, Value::Int(0) | Value::Uint(0)] => Err(Failure::new("division by zero")),
        [Value::Int(one), Value::Int(other)] => integer(one.checked_div(*other)),
        [Value::Uint(one), Value::Uint(other)] => unsigned(one.checked_div(*other)),
        [Value::Double(one), Value::Double(other)] => Ok(Value::Double(one / other)),
        _ => Err(wrong()),
    }
}

fn remainder(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [_, Value::Int(0) | Value::Uint(0)] => Err(Failure::new("modulus by zero")),
        [Value::Int(one), Value::Int(other)] => integer(one.checked_rem(*other)),
        [Value::Uint(one), Value::Uint(other)] => unsigned(one.checked_rem(*other)),
        _ => Err(wrong()),
    }
}

fn negate(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Int(value)] => integer(value.checked_neg()),
        [Value::Double(value)] => Ok(Value::Double(-value)),
        [Value::Duration(value)] => duration(value.checked_neg()),
        _ => Err(wrong()),
    }
}

fn not(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Bool(value)] => Ok(Value::Bool(!value)),
        _ => Err(wrong()),
    }
}

/// Compare two values. This can take longer than the sizes say, because they can contain others.
pub(super) fn is_equal(meter: &mut Meter, one: &Value, other: &Value) -> Result<bool, Failure> {
    let mut compared = 0;
    let is_equal = one.equals(other, &mut compared);
    let expected = one.size().min(other.size()).max(1);
    meter.charge(tenth(compared).saturating_sub(tenth(expected)))?;
    Ok(is_equal)
}

fn equal(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [one, other] = arguments else {
        return Err(wrong());
    };
    is_equal(meter, one, other).map(Value::Bool)
}

fn different(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [one, other] = arguments else {
        return Err(wrong());
    };
    Ok(Value::Bool(!is_equal(meter, one, other)?))
}

fn order(arguments: &[Value]) -> Result<Option<Ordering>, Failure> {
    let [one, other] = arguments else {
        return Err(wrong());
    };
    match one.compare(other) {
        Some(order) => Ok(Some(order)),
        None if [one, other].iter().any(|value| is_nan(value)) => Ok(None),
        None => Err(wrong()),
    }
}

fn is_nan(value: &Value) -> bool {
    matches!(value, Value::Double(number) if number.is_nan())
}

fn less(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(order(arguments)?.is_some_and(Ordering::is_lt)))
}

fn at_most(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(order(arguments)?.is_some_and(Ordering::is_le)))
}

fn greater(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(order(arguments)?.is_some_and(Ordering::is_gt)))
}

fn at_least(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(order(arguments)?.is_some_and(Ordering::is_ge)))
}

fn is_in(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [value, Value::List(list)] => {
            for item in &list.items {
                if is_equal(meter, value, item)? {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        [value, Value::Map(entries)] => {
            let key = Key::new(value);
            Ok(Value::Bool(
                key.is_some_and(|key| entries.contains_key(&key)),
            ))
        }
        _ => Err(wrong()),
    }
}

/// The item or entry at an index. `None` if there is none.
pub(super) fn at_index<'a>(value: &'a Value, index: &Value) -> Result<Option<&'a Value>, Failure> {
    let key = Key::new(index);
    match (value, key) {
        (Value::List(list), Some(key @ (Key::Int(_) | Key::Uint(_)))) => {
            let index = match key {
                Key::Int(index) => usize::try_from(index).ok(),
                Key::Uint(index) => usize::try_from(index).ok(),
                _ => None,
            };
            Ok(index.and_then(|index| list.items.get(index)))
        }
        (Value::Map(entries), Some(key)) => Ok(entries.get(&key)),
        _ => Err(wrong()),
    }
}

fn index(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [value, index] = arguments else {
        return Err(wrong());
    };
    if let Value::Optional(inner) = value {
        let Some(inner) = inner else {
            return Ok(Value::Optional(None));
        };
        let found = at_index(inner, index)?.cloned();
        return Ok(Value::Optional(found.map(Arc::new)));
    }
    let found = at_index(value, index)?.cloned();
    found.ok_or_else(|| {
        let name = index.convert_to_text().unwrap_or_default();
        Failure::new(match value {
            Value::List(_) => format!("index out of bounds: {name}"),
            _ => format!("no such key: {name}"),
        })
    })
}

fn optional_index(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [value, index] = arguments else {
        return Err(wrong());
    };
    let value = match value {
        Value::Optional(None) => return Ok(Value::Optional(None)),
        Value::Optional(Some(inner)) => inner,
        other => other,
    };
    let found = at_index(value, index)?.cloned();
    Ok(Value::Optional(found.map(Arc::new)))
}

const ONE: Cost = Cost::Fixed(1);
/// One line of a table: the signature with `>` between the object and the name.
type Row = (&'static str, Cost, Run);

const OPERATORS: &[Row] = &[
    ("_+_(int, int): int", ONE, add),
    ("_+_(uint, uint): uint", ONE, add),
    ("_+_(double, double): double", ONE, add),
    ("_+_(string, string): string", Cost::Both, add),
    ("_+_(bytes, bytes): bytes", Cost::Both, add),
    ("_+_(list(A), list(A)): list(A)", ONE, add),
    ("_+_(duration, duration): duration", ONE, add),
    ("_+_(timestamp, duration): timestamp", ONE, add),
    ("_+_(duration, timestamp): timestamp", ONE, add),
    ("_-_(int, int): int", ONE, subtract),
    ("_-_(uint, uint): uint", ONE, subtract),
    ("_-_(double, double): double", ONE, subtract),
    ("_-_(duration, duration): duration", ONE, subtract),
    ("_-_(timestamp, duration): timestamp", ONE, subtract),
    ("_-_(timestamp, timestamp): duration", ONE, subtract),
    ("_*_(int, int): int", ONE, multiply),
    ("_*_(uint, uint): uint", ONE, multiply),
    ("_*_(double, double): double", ONE, multiply),
    ("_/_(int, int): int", ONE, divide),
    ("_/_(uint, uint): uint", ONE, divide),
    ("_/_(double, double): double", ONE, divide),
    ("_%_(int, int): int", ONE, remainder),
    ("_%_(uint, uint): uint", ONE, remainder),
    ("-_(int): int", ONE, negate),
    ("-_(double): double", ONE, negate),
    ("-_(duration): duration", ONE, negate),
    ("!_(bool): bool", ONE, not),
    ("_==_(A, A): bool", Cost::Shorter, equal),
    ("_!=_(A, A): bool", Cost::Shorter, different),
    ("@in(A, list(A)): bool", Cost::Items(1), is_in),
    ("@in(A, map(A, B)): bool", ONE, is_in),
    ("_[_](list(A), int): A", ONE, index),
    ("_[_](map(A, B), A): B", ONE, index),
    ("_[_](optional(list(A)), int): optional(A)", ONE, index),
    ("_[_](optional(map(A, B)), A): optional(B)", ONE, index),
    ("_[?_](list(A), int): optional(A)", ONE, optional_index),
    ("_[?_](map(A, B), A): optional(B)", ONE, optional_index),
    (
        "_[?_](optional(list(A)), int): optional(A)",
        ONE,
        optional_index,
    ),
    (
        "_[?_](optional(map(A, B)), A): optional(B)",
        ONE,
        optional_index,
    ),
];

/// The operators that compare, and types whose values have an order.
pub(super) fn comparison(name: &str) -> Option<Run> {
    Some(match name {
        "_<_" => less,
        "_<=_" => at_most,
        "_>_" => greater,
        "_>=_" => at_least,
        _ => return None,
    })
}

fn size(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Text(..) | Value::Bytes(_) | Value::List(_) | Value::Map(_)] => {
            integer(i64::try_from(arguments[0].size()).ok())
        }
        _ => Err(wrong()),
    }
}

fn itself(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    arguments.first().cloned().ok_or_else(wrong)
}

fn type_of(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let value = arguments.first().ok_or_else(wrong)?;
    Ok(Value::Type(value.type_name().into()))
}

fn to_bool(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [value @ Value::Bool(_)] => Ok(value.clone()),
        [Value::Text(text, _)] => match &**text {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(Value::Bool(true)),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(Value::Bool(false)),
            _ => Err(Failure::new("cannot convert the string to bool")),
        },
        _ => Err(wrong()),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "the range is checked, and rounding is expected"
)]
fn to_int(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Int(value)] => Ok(Value::Int(*value)),
        [Value::Uint(value)] => integer(i64::try_from(*value).ok()),
        [Value::Double(value)] => {
            let is_possible = *value > i64::MIN as f64 && *value < i64::MAX as f64;
            integer(is_possible.then_some(*value as i64))
        }
        [Value::Text(text, _)] => {
            let number = text.parse().ok().map(Value::Int);
            number.ok_or_else(|| Failure::new("cannot convert the string to int"))
        }
        [Value::Timestamp(value)] => Ok(Value::Int(value.as_second())),
        [Value::Duration(value)] => Ok(Value::Int(value.as_nanos() as i64)),
        _ => Err(wrong()),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the range is checked, and rounding is expected"
)]
fn to_uint(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Uint(value)] => Ok(Value::Uint(*value)),
        [Value::Int(value)] => unsigned(u64::try_from(*value).ok()),
        [Value::Double(value)] => {
            let is_possible = *value >= 0.0 && *value < u64::MAX as f64;
            unsigned(is_possible.then_some(*value as u64))
        }
        [Value::Text(text, _)] => {
            let number = text.parse().ok().map(Value::Uint);
            number.ok_or_else(|| Failure::new("cannot convert the string to uint"))
        }
        _ => Err(wrong()),
    }
}

#[expect(clippy::cast_precision_loss, reason = "rounding is expected")]
fn to_double(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Double(value)] => Ok(Value::Double(*value)),
        [Value::Int(value)] => Ok(Value::Double(*value as f64)),
        [Value::Uint(value)] => Ok(Value::Double(*value as f64)),
        [Value::Text(text, _)] => {
            let number = text.parse().ok().map(Value::Double);
            number.ok_or_else(|| Failure::new("cannot convert the string to double"))
        }
        _ => Err(wrong()),
    }
}

fn to_text(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [text @ Value::Text(..)] => Ok(text.clone()),
        [value] => value.convert_to_text().map(Value::text).ok_or_else(|| {
            let is_bytes = matches!(value, Value::Bytes(_));
            if is_bytes {
                Failure::new("invalid UTF-8 in bytes, cannot convert to string")
            } else {
                wrong()
            }
        }),
        _ => Err(wrong()),
    }
}

fn to_bytes(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [bytes @ Value::Bytes(_)] => Ok(bytes.clone()),
        [Value::Text(text, _)] => Ok(Value::Bytes(text.as_bytes().into())),
        _ => Err(wrong()),
    }
}

const BASIC: &[Row] = &[
    ("size(string): int", ONE, size),
    ("size(bytes): int", ONE, size),
    ("size(list(A)): int", ONE, size),
    ("size(map(A, B)): int", ONE, size),
    ("string>size(): int", ONE, size),
    ("bytes>size(): int", ONE, size),
    ("list(A)>size(): int", ONE, size),
    ("map(A, B)>size(): int", ONE, size),
    ("dyn(A): dyn", ONE, itself),
    ("type(A): type", ONE, type_of),
    ("bool(bool): bool", ONE, to_bool),
    ("bool(string): bool", ONE, to_bool),
    ("int(int): int", ONE, to_int),
    ("int(uint): int", ONE, to_int),
    ("int(double): int", ONE, to_int),
    ("int(string): int", ONE, to_int),
    ("int(timestamp): int", ONE, to_int),
    ("int(duration): int", ONE, to_int),
    ("uint(uint): uint", ONE, to_uint),
    ("uint(int): uint", ONE, to_uint),
    ("uint(double): uint", ONE, to_uint),
    ("uint(string): uint", ONE, to_uint),
    ("double(double): double", ONE, to_double),
    ("double(int): double", ONE, to_double),
    ("double(uint): double", ONE, to_double),
    ("double(string): double", ONE, to_double),
    ("string(string): string", ONE, to_text),
    ("string(bool): string", ONE, to_text),
    ("string(int): string", ONE, to_text),
    ("string(uint): string", ONE, to_text),
    ("string(double): string", ONE, to_text),
    ("string(bytes): string", Cost::Read(0, 1), to_text),
    ("string(timestamp): string", ONE, to_text),
    ("string(duration): string", ONE, to_text),
    ("string(ip): string", ONE, to_text),
    ("string(cidr): string", ONE, to_text),
    ("bytes(bytes): bytes", ONE, to_bytes),
    ("bytes(string): bytes", Cost::Read(0, 1), to_bytes),
];

/// Read a time in the format of RFC 3339.
pub(super) fn parse_time(text: &str) -> Option<Timestamp> {
    crate::api::document::parse_timestamp(text)?;
    text.parse().ok()
}

/// Read a duration as Go writes it, such as `1h30m`.
pub(super) fn parse_duration(text: &str) -> Option<SignedDuration> {
    let (is_negative, mut rest) = match text.strip_prefix(['-', '+']) {
        Some(rest) => (text.starts_with('-'), rest),
        None => (false, text),
    };
    if rest == "0" {
        return Some(SignedDuration::ZERO);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total: i128 = 0;
    while !rest.is_empty() {
        let end = rest.find(|character: char| !character.is_ascii_digit() && character != '.')?;
        let (number, tail) = rest.split_at(end);
        let units = [
            ("ns", 1),
            ("us", 1_000),
            ("\u{b5}s", 1_000),
            ("\u{3bc}s", 1_000),
            ("ms", 1_000_000),
            ("s", 1_000_000_000),
            ("m", 60_000_000_000),
            ("h", 3_600_000_000_000_i128),
        ];
        // The unit is everything until the next number.
        let end = tail.find(|character: char| character.is_ascii_digit() || character == '.');
        let (unit, tail) = tail.split_at(end.unwrap_or(tail.len()));
        let (_, factor) = units.iter().find(|(name, _)| *name == unit)?;
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        if whole.is_empty() && fraction.is_empty() {
            return None;
        }
        let whole: i128 = match whole {
            "" => 0,
            whole => whole.parse().ok()?,
        };
        total = total.checked_add(whole.checked_mul(*factor)?)?;
        let mut unit = *factor;
        for digit in fraction.bytes() {
            unit /= 10;
            total += i128::from(digit.checked_sub(b'0').filter(|digit| *digit < 10)?) * unit;
        }
        rest = tail;
    }
    let total = if is_negative { -total } else { total };
    Some(SignedDuration::from_nanos(i64::try_from(total).ok()?))
}

fn to_time(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [value @ Value::Timestamp(_)] => Ok(value.clone()),
        [Value::Int(seconds)] => time(Timestamp::from_second(*seconds)),
        [Value::Text(text, _)] => {
            let time = parse_time(text).map(Value::Timestamp);
            time.ok_or_else(|| Failure::new(format!("cannot parse the timestamp {text:?}")))
        }
        _ => Err(wrong()),
    }
}

fn to_duration(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [value @ Value::Duration(_)] => Ok(value.clone()),
        [Value::Int(nanoseconds)] => Ok(Value::Duration(SignedDuration::from_nanos(*nanoseconds))),
        [Value::Text(text, _)] => {
            let duration = parse_duration(text).map(Value::Duration);
            duration.ok_or_else(|| Failure::new(format!("cannot parse the duration {text:?}")))
        }
        _ => Err(wrong()),
    }
}

/// The local time for a function with an optional name of a time zone.
fn local(arguments: &[Value]) -> Result<ZonedDateTime, Failure> {
    let (time, zone) = match arguments {
        [Value::Timestamp(time)] => (time, "UTC"),
        [Value::Timestamp(time), Value::Text(zone, _)] => (time, &**zone),
        _ => return Err(wrong()),
    };
    let unknown = || Failure::new(format!("unknown time zone {zone}"));
    if zone.is_empty() || zone == "UTC" {
        return Ok(time.to_zoned_datetime(TimeZone::UTC));
    }
    let Some((hours, minutes)) = zone.split_once(':') else {
        let zone = TimeZone::get(zone).map_err(|_| unknown())?;
        return Ok(time.to_zoned_datetime(zone));
    };
    let sign = if hours.starts_with('-') { -1 } else { 1 };
    let hours: i32 = hours.parse().map_err(|_| unknown())?;
    let minutes: i32 = minutes.parse().map_err(|_| unknown())?;
    if hours.abs() > 24 || !(0..60).contains(&minutes) {
        return Err(unknown());
    }
    let offset = jiff::tz::Offset::from_seconds(hours * 3600 + sign * minutes * 60);
    Ok(time.to_zoned_datetime(TimeZone::fixed(offset.map_err(|_| unknown())?)))
}

/// A function for a part of a time or duration.
macro_rules! part {
    ($name:ident, $time:expr, $duration:expr) => {
        fn $name(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
            if let [Value::Duration(value)] = arguments {
                let get: fn(&SignedDuration) -> Option<i64> = $duration;
                return get(value).map(Value::Int).ok_or_else(wrong);
            }
            let get: fn(&ZonedDateTime) -> i64 = $time;
            Ok(Value::Int(get(&local(arguments)?)))
        }
    };
}
part!(year, |time| time.year().into(), |_| None);
part!(month, |time| i64::from(time.month()) - 1, |_| None);
part!(date, |time| time.day().into(), |_| None);
part!(day_of_month, |time| i64::from(time.day()) - 1, |_| None);
part!(
    day_of_week,
    |time| time.weekday().to_sunday_zero_offset().into(),
    |_| None
);
part!(
    day_of_year,
    |time| i64::from(time.day_of_year()) - 1,
    |_| None
);
part!(hours, |time| time.hour().into(), |value| Some(
    value.as_hours()
));
part!(minutes, |time| time.minute().into(), |value| Some(
    value.as_mins()
));
part!(seconds, |time| time.second().into(), |value| Some(
    value.as_secs()
));
part!(milliseconds, |time| time.millisecond().into(), |value| {
    i64::try_from(value.as_millis()).ok()
});

const TIMES: &[Row] = &[
    ("timestamp(timestamp): timestamp", ONE, to_time),
    ("timestamp(string): timestamp", ONE, to_time),
    ("timestamp(int): timestamp", ONE, to_time),
    ("duration(duration): duration", ONE, to_duration),
    ("duration(string): duration", ONE, to_duration),
    ("duration(int): duration", ONE, to_duration),
    ("timestamp>getFullYear(): int", ONE, year),
    ("timestamp>getFullYear(string): int", ONE, year),
    ("timestamp>getMonth(): int", ONE, month),
    ("timestamp>getMonth(string): int", ONE, month),
    ("timestamp>getDate(): int", ONE, date),
    ("timestamp>getDate(string): int", ONE, date),
    ("timestamp>getDayOfMonth(): int", ONE, day_of_month),
    ("timestamp>getDayOfMonth(string): int", ONE, day_of_month),
    ("timestamp>getDayOfWeek(): int", ONE, day_of_week),
    ("timestamp>getDayOfWeek(string): int", ONE, day_of_week),
    ("timestamp>getDayOfYear(): int", ONE, day_of_year),
    ("timestamp>getDayOfYear(string): int", ONE, day_of_year),
    ("timestamp>getHours(): int", ONE, hours),
    ("timestamp>getHours(string): int", ONE, hours),
    ("duration>getHours(): int", ONE, hours),
    ("timestamp>getMinutes(): int", ONE, minutes),
    ("timestamp>getMinutes(string): int", ONE, minutes),
    ("duration>getMinutes(): int", ONE, minutes),
    ("timestamp>getSeconds(): int", ONE, seconds),
    ("timestamp>getSeconds(string): int", ONE, seconds),
    ("duration>getSeconds(): int", ONE, seconds),
    ("timestamp>getMilliseconds(): int", ONE, milliseconds),
    ("timestamp>getMilliseconds(string): int", ONE, milliseconds),
    ("duration>getMilliseconds(): int", ONE, milliseconds),
];

/// Make a function out of one that gets texts and numbers.
macro_rules! on_text {
    ($name:ident, [$($argument:pat),+], $result:expr) => {
        fn $name(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
            match arguments {
                [$($argument),+] => $result,
                _ => Err(wrong()),
            }
        }
    };
}
use Value::{Int, Text};
on_text!(
    contains,
    [Text(text, _), Text(part, _)],
    Ok(Value::Bool(text.contains(&**part)))
);
on_text!(
    starts_with,
    [Text(text, _), Text(part, _)],
    Ok(Value::Bool(text.starts_with(&**part)))
);
on_text!(
    ends_with,
    [Text(text, _), Text(part, _)],
    Ok(Value::Bool(text.ends_with(&**part)))
);
on_text!(
    lower,
    [Text(text, _)],
    Ok(Value::text(text.to_ascii_lowercase()))
);
on_text!(
    upper,
    [Text(text, _)],
    Ok(Value::text(text.to_ascii_uppercase()))
);
on_text!(
    trim,
    [Text(text, _)],
    Ok(Value::text(text.trim().to_owned()))
);
on_text!(quote, [Text(text, _)], Ok(Value::text(text::quote(text))));

fn char_at(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, count), Int(index)] = arguments else {
        return Err(wrong());
    };
    let at = usize::try_from(*index).ok().filter(|at| at <= count);
    let at = at.ok_or_else(|| Failure::new(format!("index out of range: {index}")))?;
    let found = if text.len() == *count {
        text.as_bytes().get(at).map(|byte| char::from(*byte))
    } else {
        // Only going through the text finds the position.
        meter.charge(at as u64 / 10)?;
        text.chars().nth(at)
    };
    Ok(Value::text(found.map(String::from).unwrap_or_default()))
}

fn substring(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let (text, count, start, end) = match arguments {
        [Text(text, count), Int(start)] => {
            let end = count_of(*count);
            (text, *count, *start, end.max(*start))
        }
        [Text(text, count), Int(start), Int(end)] => (text, *count, *start, *end),
        _ => return Err(wrong()),
    };
    if start > end {
        let message = format!("invalid substring range. start: {start}, end: {end}");
        return Err(Failure::new(message));
    }
    let position = |index: i64| {
        let position = usize::try_from(index).ok().filter(|index| *index <= count);
        position.ok_or_else(|| Failure::new(format!("index out of range: {index}")))
    };
    let (start, end) = (position(start)?, position(end)?);
    let part: String = text.chars().skip(start).take(end - start).collect();
    Ok(Value::text(part))
}

fn count_of(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

fn index_of(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    if let [Value::List(list), wanted] = arguments {
        for (index, item) in list.items.iter().enumerate() {
            if is_equal(meter, item, wanted)? {
                return Ok(Int(count_of(index)));
            }
        }
        return Ok(Int(-1));
    }
    let (text, part, start) = match arguments {
        [Text(text, _), Text(part, _)] => (text, part, 0),
        [Text(text, _), Text(part, _), Int(start)] => (text, part, *start),
        _ => return Err(wrong()),
    };
    let start = usize::try_from(start);
    let start = start.map_err(|_| Failure::new("index out of range"))?;
    let found = text::find(text, part, start);
    Ok(Int(found.map_or(-1, count_of)))
}

fn last_index_of(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    if let [Value::List(list), wanted] = arguments {
        for (index, item) in list.items.iter().enumerate().rev() {
            if is_equal(meter, item, wanted)? {
                return Ok(Int(count_of(index)));
            }
        }
        return Ok(Int(-1));
    }
    let (text, part, last) = match arguments {
        [Text(text, _), Text(part, _)] => (text, part, None),
        [Text(text, _), Text(part, _), Int(last)] => {
            let last = usize::try_from(*last);
            let last = last.map_err(|_| Failure::new("index out of range"))?;
            (text, part, Some(last))
        }
        _ => return Err(wrong()),
    };
    let found = text::find_last(text, part, last);
    Ok(Int(found.map_or(-1, count_of)))
}

fn replace(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let (text, old, new, limit) = match arguments {
        [Text(text, _), Text(old, _), Text(new, _)] => (text, old, new, usize::MAX),
        [Text(text, _), Text(old, _), Text(new, _), Int(limit)] => {
            // Negative numbers mean that there is no limit.
            let limit = usize::try_from(*limit).unwrap_or(usize::MAX);
            (text, old, new, limit)
        }
        _ => return Err(wrong()),
    };
    let count = text.matches(&**old).take(limit).count();
    // The result can be much longer than the texts.
    meter.charge(count.saturating_mul(new.len()) as u64 / 10)?;
    Ok(Value::text(text.replacen(&**old, new, limit)))
}

fn split(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let (text, separator, limit) = match arguments {
        [Text(text, _), Text(separator, _)] => (text, separator, -1),
        [Text(text, _), Text(separator, _), Int(limit)] => (text, separator, *limit),
        _ => return Err(wrong()),
    };
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let parts = text::split(text, separator, limit);
    Ok(Value::list(parts.into_iter().map(Value::text).collect()))
}

fn join(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let (list, separator) = match arguments {
        [Value::List(list)] => (list, ""),
        [Value::List(list), Text(separator, _)] => (list, &**separator),
        _ => return Err(wrong()),
    };
    let parts = list.items.iter().map(|item| match item {
        Text(text, _) => Ok(&**text),
        _ => Err(wrong()),
    });
    let parts: Vec<_> = parts.collect::<Result<_, _>>()?;
    // The items can be the same long text many times.
    let length = parts.iter().map(|part| part.len() + separator.len());
    meter.check(length.sum::<usize>() as u64 / 10)?;
    Ok(Value::text(parts.join(separator)))
}

fn matches(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _), Text(pattern, _)] = arguments else {
        return Err(wrong());
    };
    Ok(Value::Bool(meter.pattern(pattern)?.is_match(text)))
}

fn find_first(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _), Text(pattern, _)] = arguments else {
        return Err(wrong());
    };
    let pattern = meter.pattern(pattern)?;
    let found = pattern
        .find(text)
        .map_or("", |found| found.as_str())
        .to_owned();
    Ok(Value::text(found))
}

fn find_all(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let (text, pattern, limit) = match arguments {
        [Text(text, _), Text(pattern, _)] => (text, pattern, -1),
        [Text(text, _), Text(pattern, _), Int(limit)] => (text, pattern, *limit),
        _ => return Err(wrong()),
    };
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let pattern = meter.pattern(pattern)?;
    let found = pattern.find_iter(text).take(limit);
    let found = found.map(|found| Value::text(found.as_str().to_owned()));
    Ok(Value::list(found.collect()))
}

/// Compile a pattern. The syntax is the one of Go.
pub(super) fn pattern(text: &str) -> Result<Regex, String> {
    regular::compile(text).map_err(|error| format!("invalid pattern: {error}"))
}

fn format_text(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _), Value::List(values)] = arguments else {
        return Err(wrong());
    };
    text::format(meter, text, &values.items).map(Value::text)
}

const READ: Cost = Cost::Read(0, 1);
const TEXTS: &[Row] = &[
    ("string>contains(string): bool", Cost::Search, contains),
    (
        "string>startsWith(string): bool",
        Cost::Read(1, 1),
        starts_with,
    ),
    ("string>endsWith(string): bool", Cost::Read(1, 1), ends_with),
    ("string>matches(string): bool", Cost::Pattern, matches),
    ("matches(string, string): bool", Cost::Pattern, matches),
    ("string>find(string): string", Cost::Pattern, find_first),
    (
        "string>findAll(string): list(string)",
        Cost::Pattern,
        find_all,
    ),
    (
        "string>findAll(string, int): list(string)",
        Cost::Pattern,
        find_all,
    ),
    ("string>charAt(int): string", ONE, char_at),
    ("string>indexOf(string): int", READ, index_of),
    ("string>indexOf(string, int): int", READ, index_of),
    ("string>lastIndexOf(string): int", READ, last_index_of),
    ("string>lastIndexOf(string, int): int", READ, last_index_of),
    ("string>lowerAscii(): string", READ, lower),
    ("string>upperAscii(): string", READ, upper),
    ("string>trim(): string", READ, trim),
    ("string>substring(int): string", READ, substring),
    ("string>substring(int, int): string", READ, substring),
    (
        "string>replace(string, string): string",
        Cost::Read(0, 2),
        replace,
    ),
    (
        "string>replace(string, string, int): string",
        Cost::Read(0, 2),
        replace,
    ),
    (
        "string>split(string): list(string)",
        Cost::Read(0, 2),
        split,
    ),
    (
        "string>split(string, int): list(string)",
        Cost::Read(0, 2),
        split,
    ),
    ("list(string)>join(): string", Cost::Written(2), join),
    ("list(string)>join(string): string", Cost::Written(2), join),
    ("string>format(list(dyn)): string", READ, format_text),
    ("strings.quote(string): string", READ, quote),
];

fn items_of(arguments: &[Value]) -> Result<&List, Failure> {
    match arguments {
        [Value::List(list), ..] => Ok(list),
        _ => Err(wrong()),
    }
}

fn compare(one: &Value, other: &Value) -> Result<Ordering, Failure> {
    one.compare(other).ok_or_else(wrong)
}

fn is_sorted(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let items = &items_of(arguments)?.items;
    for pair in items.windows(2) {
        if compare(&pair[0], &pair[1])?.is_gt() {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn sum(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let mut items = items_of(arguments)?.items.iter().cloned();
    let Some(first) = items.next() else {
        // The second one is the zero of the right type, if it is known.
        return Ok(arguments.get(1).cloned().unwrap_or(Int(0)));
    };
    let is_possible = matches!(
        first,
        Int(_) | Value::Uint(_) | Value::Double(_) | Value::Duration(_)
    );
    if !is_possible {
        return Err(wrong());
    }
    items.try_fold(first, |sum, item| add(meter, &[sum, item]))
}

fn extreme(arguments: &[Value], wanted: Ordering, name: &str) -> Result<Value, Failure> {
    let mut items = items_of(arguments)?.items.iter();
    let first = items.next();
    let mut best = first.ok_or_else(|| Failure::new(format!("{name} called on empty list")))?;
    for item in items {
        if compare(item, best)? == wanted {
            best = item;
        }
    }
    Ok(best.clone())
}

fn smallest(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    extreme(arguments, Ordering::Less, "min")
}

fn largest(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    extreme(arguments, Ordering::Greater, "max")
}

fn includes(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::List(_), _] => {
            let index = index_of(meter, arguments)?;
            Ok(Value::Bool(!matches!(index, Int(-1))))
        }
        [one, other] => is_equal(meter, one, other).map(Value::Bool),
        _ => Err(wrong()),
    }
}

fn slice(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Value::List(list), Int(start), Int(end)] = arguments else {
        return Err(wrong());
    };
    let range = usize::try_from(*start).ok().zip(usize::try_from(*end).ok());
    let part = range.and_then(|(start, end)| list.items.get(start..end));
    let part = part.ok_or_else(|| {
        let length = list.items.len();
        Failure::new(format!(
            "cannot slice({start}, {end}), list is length {length}"
        ))
    })?;
    Ok(Value::list(part.to_vec()))
}

fn flatten(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let depth = match arguments {
        [_] => 1,
        [_, Int(depth)] if *depth >= 0 => *depth,
        [_, Int(_)] => return Err(Failure::new("level must be non-negative")),
        _ => return Err(wrong()),
    };
    let mut items = items_of(arguments)?.items.clone();
    for _ in 0..depth {
        let is_flat = !items.iter().any(|item| matches!(item, Value::List(_)));
        if is_flat {
            break;
        }
        let length: u64 = items.iter().map(Value::size).sum();
        meter.charge(length / 10)?;
        let flat = items.into_iter().flat_map(|item| match item {
            Value::List(list) => list.items.clone(),
            other => vec![other],
        });
        items = flat.collect();
    }
    Ok(Value::list(items))
}

/// Sort values by keys.
pub(super) fn sort_by(meter: &mut Meter, mut pairs: Vec<(Value, Value)>) -> Result<Value, Failure> {
    meter.charge(pairs.len() as u64)?;
    let mut problem = None;
    pairs.sort_by(|(one, _), (other, _)| {
        one.compare(other).unwrap_or_else(|| {
            problem = Some(wrong());
            Ordering::Equal
        })
    });
    match problem {
        Some(problem) => Err(problem),
        None => Ok(Value::list(
            pairs.into_iter().map(|(_, item)| item).collect(),
        )),
    }
}

fn sort(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let items = items_of(arguments)?.items.iter();
    let pairs = items.map(|item| (item.clone(), item.clone()));
    sort_by(meter, pairs.collect())
}

fn reverse(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let items = items_of(arguments)?.items.iter();
    Ok(Value::list(items.rev().cloned().collect()))
}

fn distinct(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let mut found: Vec<Value> = Vec::new();
    for item in &items_of(arguments)?.items {
        let mut is_new = true;
        for other in &found {
            meter.charge(1)?;
            if is_equal(meter, item, other)? {
                is_new = false;
                break;
            }
        }
        if is_new {
            found.push(item.clone());
        }
    }
    Ok(Value::list(found))
}

fn range(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Int(count)] = arguments else {
        return Err(wrong());
    };
    meter.charge(u64::try_from(*count).unwrap_or(0))?;
    Ok(Value::list((0..*count).map(Int).collect()))
}

fn first(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let item = items_of(arguments)?.items.first();
    Ok(Value::Optional(item.cloned().map(Arc::new)))
}

fn last(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let item = items_of(arguments)?.items.last();
    Ok(Value::Optional(item.cloned().map(Arc::new)))
}

const CONTENTS: Cost = Cost::Contents(0);
const LISTS: &[Row] = &[
    ("list(A)>isSorted(): bool", CONTENTS, is_sorted),
    ("list(A)>sum(): A", CONTENTS, sum),
    ("list(A)>@sum(A): A", CONTENTS, sum),
    ("list(A)>min(): A", CONTENTS, smallest),
    ("list(A)>max(): A", CONTENTS, largest),
    ("list(A)>indexOf(A): int", CONTENTS, index_of),
    ("list(A)>lastIndexOf(A): int", CONTENTS, last_index_of),
    ("dyn>includes(dyn): bool", Cost::Items(0), includes),
    ("list(A)>slice(int, int): list(A)", Cost::Items(0), slice),
    ("list(list(A))>flatten(): list(A)", Cost::Items(0), flatten),
    ("list(dyn)>flatten(int): list(dyn)", Cost::Items(0), flatten),
    ("list(A)>sort(): list(A)", CONTENTS, sort),
    ("list(A)>reverse(): list(A)", Cost::Items(0), reverse),
    ("list(A)>distinct(): list(A)", CONTENTS, distinct),
    ("lists.range(int): list(int)", ONE, range),
    ("list(A)>first(): optional(A)", ONE, first),
    ("list(A)>last(): optional(A)", ONE, last),
];

fn set_contains(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Value::List(all), Value::List(wanted)] = arguments else {
        return Err(wrong());
    };
    for wanted in &wanted.items {
        let mut is_found = false;
        for item in &all.items {
            meter.charge(1)?;
            if is_equal(meter, item, wanted)? {
                is_found = true;
                break;
            }
        }
        if !is_found {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn set_equivalent(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [one, other] = arguments else {
        return Err(wrong());
    };
    for pair in [[one.clone(), other.clone()], [other.clone(), one.clone()]] {
        if !matches!(set_contains(meter, &pair)?, Value::Bool(true)) {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

fn set_intersects(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Value::List(one), Value::List(other)] = arguments else {
        return Err(wrong());
    };
    for item in &one.items {
        for other in &other.items {
            meter.charge(1)?;
            if is_equal(meter, item, other)? {
                return Ok(Value::Bool(true));
            }
        }
    }
    Ok(Value::Bool(false))
}

const SETS: &[Row] = &[
    ("sets.contains(list(A), list(A)): bool", ONE, set_contains),
    (
        "sets.equivalent(list(A), list(A)): bool",
        ONE,
        set_equivalent,
    ),
    (
        "sets.intersects(list(A), list(A)): bool",
        ONE,
        set_intersects,
    ),
];

fn optional_none(_: &mut Meter, _: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Optional(None))
}

fn optional_of(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    arguments
        .first()
        .cloned()
        .map(Value::some)
        .ok_or_else(wrong)
}

fn optional_not_zero(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let value = arguments.first().ok_or_else(wrong)?;
    Ok(match value.is_zero() {
        true => Value::Optional(None),
        false => Value::some(value.clone()),
    })
}

fn optional_value(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Optional(Some(value))] => Ok((**value).clone()),
        [Value::Optional(None)] => Err(Failure::new("optional.none() dereference")),
        _ => Err(wrong()),
    }
}

fn optional_has_value(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    match arguments {
        [Value::Optional(value)] => Ok(Value::Bool(value.is_some())),
        _ => Err(wrong()),
    }
}

fn unwrap(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let items = items_of(arguments)?.items.iter();
    let items = items.filter_map(|item| match item {
        Value::Optional(value) => value.as_deref().cloned(),
        other => Some(other.clone()),
    });
    Ok(Value::list(items.collect()))
}

const OPTIONALS: &[Row] = &[
    ("optional.none(): optional(A)", ONE, optional_none),
    ("optional.of(A): optional(A)", ONE, optional_of),
    (
        "optional.ofNonZeroValue(A): optional(A)",
        ONE,
        optional_not_zero,
    ),
    ("optional(A)>value(): A", ONE, optional_value),
    ("optional(A)>hasValue(): bool", ONE, optional_has_value),
    (
        "optional.unwrap(list(optional(A))): list(A)",
        Cost::Items(0),
        unwrap,
    ),
    (
        "list(optional(A))>unwrapOpt(): list(A)",
        Cost::Items(0),
        unwrap,
    ),
];

/// An amount of a resource, such as `100m` or `1Gi`, in billionths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Quantity(i128);

const BILLION: i128 = 1_000_000_000;

impl Quantity {
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.trim_start_matches(['+', '-']);
        if text.len() - digits.len() > 1 {
            return None;
        }
        let end = digits.find(|character: char| !character.is_ascii_digit() && character != '.');
        let (number, suffix) = digits.split_at(end.unwrap_or(digits.len()));
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        if whole.is_empty() && fraction.is_empty() || fraction.contains('.') {
            return None;
        }
        // The value is the digits times the numerator, divided by the denominator.
        let (mut numerator, mut denominator) = (BILLION, 1_i128);
        match suffix {
            "" => {}
            "n" => denominator = BILLION,
            "u" => denominator = 1_000_000,
            "m" => denominator = 1000,
            "k" => numerator *= 1000,
            "M" => numerator *= 1_000_000,
            "G" => numerator *= BILLION,
            "T" => numerator *= BILLION * 1000,
            "P" => numerator *= BILLION * 1_000_000,
            "E" => numerator *= BILLION * BILLION,
            _ => {
                if let Some(exponent) = suffix.strip_prefix(['e', 'E']) {
                    let exponent: i32 = exponent.parse().ok()?;
                    let power = 10_i128.checked_pow(exponent.unsigned_abs())?;
                    if exponent < 0 {
                        denominator = power;
                    } else {
                        numerator = numerator.checked_mul(power)?;
                    }
                } else {
                    let units = ["Ki", "Mi", "Gi", "Ti", "Pi", "Ei"];
                    let position = units.iter().position(|unit| *unit == suffix)?;
                    numerator <<= 10 * (position + 1);
                }
            }
        }
        // More digits than this have no effect.
        let fraction = &fraction[..fraction.len().min(18)];
        let digits: i128 = format!("{whole}{fraction}").parse().ok()?;
        let scale = 10_i128.checked_pow(u32::try_from(fraction.len()).ok()?)?;
        denominator = denominator.checked_mul(scale)?;
        // Upstream rounds up as well.
        let amount = digits.checked_mul(numerator)?;
        let amount = amount / denominator + i128::from(amount % denominator != 0);
        Some(Self(if text.starts_with('-') {
            -amount
        } else {
            amount
        }))
    }
}

fn to_quantity(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _)] = arguments else {
        return Err(wrong());
    };
    let quantity = Quantity::parse(text).map(Value::Quantity);
    quantity.ok_or_else(|| {
        Failure::new(
            "quantities must match the regular expression \
             '^([+-]?[0-9.]+)([eEinumkKMGTP]*[-+]?[0-9]*)$'",
        )
    })
}

fn is_quantity(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let is_valid = matches!(arguments, [Text(text, _)] if Quantity::parse(text).is_some());
    Ok(Value::Bool(is_valid))
}

fn quantity(arguments: &[Value]) -> Result<Quantity, Failure> {
    match arguments {
        [Value::Quantity(quantity), ..] => Ok(*quantity),
        _ => Err(wrong()),
    }
}

fn whole(quantity: Quantity) -> Option<i64> {
    let is_whole = quantity.0 % BILLION == 0;
    let value = i64::try_from(quantity.0 / BILLION).ok();
    value.filter(|_| is_whole)
}

fn sign(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let sign = quantity(arguments)?.0.signum();
    Ok(Int(i64::try_from(sign).unwrap_or(0)))
}

fn is_whole(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(whole(quantity(arguments)?).is_some()))
}

fn as_integer(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let value = whole(quantity(arguments)?).map(Int);
    value.ok_or_else(|| Failure::new("cannot convert value to integer"))
}

#[expect(clippy::cast_precision_loss, reason = "the result is approximate")]
fn as_double(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Double(quantity(arguments)?.0 as f64 / 1e9))
}

fn change_quantity(arguments: &[Value], sign: i128) -> Result<Value, Failure> {
    let (one, other) = match arguments {
        [Value::Quantity(one), Value::Quantity(other)] => (one.0, other.0),
        [Value::Quantity(one), Int(other)] => (one.0, i128::from(*other) * BILLION),
        _ => return Err(wrong()),
    };
    let result = one.checked_add(sign * other).map(Quantity);
    let result = result.map(Value::Quantity);
    result.ok_or_else(|| Failure::new("quantity out of range"))
}

fn add_quantity(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    change_quantity(arguments, 1)
}

fn subtract_quantity(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    change_quantity(arguments, -1)
}

/// The order of two quantities or versions.
fn special_order(arguments: &[Value]) -> Result<Ordering, Failure> {
    match arguments {
        [Value::Quantity(one), Value::Quantity(other)] => Ok(one.cmp(other)),
        [Value::Version(one), Value::Version(other)] => Ok(one.cmp_precedence(other)),
        _ => Err(wrong()),
    }
}

fn special_compare(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Int(special_order(arguments)? as i64))
}

fn special_greater(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(special_order(arguments)?.is_gt()))
}

fn special_less(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(special_order(arguments)?.is_lt()))
}

/// Read a semantic version. Users often write them with a `v`, or with missing parts.
fn parse_version(arguments: &[Value]) -> Option<semver::Version> {
    let (text, normalize) = match arguments {
        [Text(text, _)] => (text, false),
        [Text(text, _), Value::Bool(normalize)] => (text, *normalize),
        _ => return None,
    };
    if !normalize {
        return semver::Version::parse(text).ok();
    }
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts: Vec<_> = text.splitn(3, '.').map(str::to_owned).collect();
    for part in &mut parts {
        if part.len() > 1 {
            let rest = part.trim_start_matches('0');
            let is_number = rest.starts_with(|first: char| first.is_ascii_digit());
            *part = format!("{}{rest}", if is_number { "" } else { "0" });
        }
    }
    if parts.len() < 3 && parts.last().is_some_and(|last| last.contains(['+', '-'])) {
        return None;
    }
    parts.resize(3, "0".to_owned());
    semver::Version::parse(&parts.join(".")).ok()
}

fn to_version(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let version = parse_version(arguments).map(Arc::new);
    let version = version.map(Value::Version);
    version.ok_or_else(|| Failure::new("invalid semantic version"))
}

fn is_version(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(parse_version(arguments).is_some()))
}

fn version_part(arguments: &[Value], part: fn(&semver::Version) -> u64) -> Result<Value, Failure> {
    match arguments {
        [Value::Version(version)] => integer(i64::try_from(part(version)).ok()),
        _ => Err(wrong()),
    }
}

fn major(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    version_part(arguments, |version| version.major)
}

fn minor(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    version_part(arguments, |version| version.minor)
}

fn patch(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    version_part(arguments, |version| version.patch)
}

/// The rules for a kind of text.
pub(crate) struct Format {
    pub name: &'static str,
    check: fn(&str) -> bool,
    message: &'static str,
}

impl fmt::Debug for Format {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name)
    }
}

const LABEL: &str = "a lowercase RFC 1123 label must consist of lower case alphanumeric characters \
                     or '-', and must start and end with an alphanumeric character";
const SUBDOMAIN: &str = "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric \
                         characters, '-' or '.', and must start and end with an alphanumeric \
                         character";
const OLD_LABEL: &str = "a DNS-1035 label must consist of lower case alphanumeric characters or \
                         '-', start with an alphabetic character, and end with an alphanumeric \
                         character";
const QUALIFIED: &str = "name part must consist of alphanumeric characters, '-', '_' or '.', and \
                         must start and end with an alphanumeric character, with an optional DNS \
                         subdomain prefix and '/'";
const VALUE: &str = "a valid label must be an empty string or consist of alphanumeric characters, \
                     '-', '_' or '.', and must start and end with an alphanumeric character";

fn is_old_label(text: &str) -> bool {
    validation::is_dns_label(text) && text.starts_with(|first: char| first.is_ascii_lowercase())
}

/// The beginning of a name can end with a hyphen, because something follows it.
fn without_end(text: &str) -> String {
    let end = text.len().checked_sub(2).filter(|_| text.ends_with('-'));
    match end.and_then(|end| text.get(..end)) {
        Some(text) => format!("{text}a"),
        None => text.to_owned(),
    }
}

static FORMATS: [Format; 13] = [
    Format {
        name: "dns1123Label",
        check: validation::is_dns_label,
        message: LABEL,
    },
    Format {
        name: "dns1123Subdomain",
        check: validation::is_dns_subdomain,
        message: SUBDOMAIN,
    },
    Format {
        name: "dns1035Label",
        check: is_old_label,
        message: OLD_LABEL,
    },
    Format {
        name: "qualifiedName",
        check: validation::is_qualified_name,
        message: QUALIFIED,
    },
    Format {
        name: "dns1123LabelPrefix",
        check: |text| validation::is_dns_label(&without_end(text)),
        message: LABEL,
    },
    Format {
        name: "dns1123SubdomainPrefix",
        check: |text| validation::is_dns_subdomain(&without_end(text)),
        message: SUBDOMAIN,
    },
    Format {
        name: "dns1035LabelPrefix",
        check: |text| is_old_label(&without_end(text)),
        message: OLD_LABEL,
    },
    Format {
        name: "labelValue",
        check: validation::is_label_value,
        message: VALUE,
    },
    Format {
        name: "uri",
        check: |text| Url::parse(text).is_some(),
        message: "invalid URI for request",
    },
    Format {
        name: "uuid",
        check: |text| format::is_valid("uuid", text),
        message: "does not match the UUID format",
    },
    Format {
        name: "byte",
        check: |text| format::is_valid("byte", text),
        message: "invalid base64",
    },
    Format {
        name: "date",
        check: |text| format::is_valid("date", text),
        message: "invalid date",
    },
    Format {
        name: "datetime",
        check: |text| format::is_valid("datetime", text),
        message: "invalid datetime",
    },
];

fn named_format(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(name, _)] = arguments else {
        return Err(wrong());
    };
    let found = FORMATS.iter().find(|format| format.name == &**name);
    Ok(Value::Optional(
        found.map(|format| Arc::new(Value::Format(format))),
    ))
}

/// The format in a call like `format.dns1123Label()`.
pub(super) fn format_constant(name: &str) -> Option<Value> {
    let name = name.strip_prefix("format.")?;
    let found = FORMATS.iter().find(|format| format.name == name);
    found.map(Value::Format)
}

fn validate(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Value::Format(format), Text(text, _)] = arguments else {
        return Err(wrong());
    };
    if (format.check)(text) {
        return Ok(Value::Optional(None));
    }
    Ok(Value::some(Value::list(vec![Value::text(format.message)])))
}

const KUBERNETES: &[Row] = &[
    ("quantity(string): quantity", READ, to_quantity),
    ("isQuantity(string): bool", READ, is_quantity),
    ("sign(quantity): int", ONE, sign),
    ("quantity>sign(): int", ONE, sign),
    ("quantity>isInteger(): bool", ONE, is_whole),
    ("quantity>asInteger(): int", ONE, as_integer),
    ("quantity>asApproximateFloat(): double", ONE, as_double),
    ("quantity>add(quantity): quantity", ONE, add_quantity),
    ("quantity>add(int): quantity", ONE, add_quantity),
    ("quantity>sub(quantity): quantity", ONE, subtract_quantity),
    ("quantity>sub(int): quantity", ONE, subtract_quantity),
    ("quantity>compareTo(quantity): int", ONE, special_compare),
    (
        "quantity>isGreaterThan(quantity): bool",
        ONE,
        special_greater,
    ),
    ("quantity>isLessThan(quantity): bool", ONE, special_less),
    ("semver(string): semver", READ, to_version),
    ("semver(string, bool): semver", READ, to_version),
    ("isSemver(string): bool", READ, is_version),
    ("isSemver(string, bool): bool", READ, is_version),
    ("semver>major(): int", ONE, major),
    ("semver>minor(): int", ONE, minor),
    ("semver>patch(): int", ONE, patch),
    ("semver>compareTo(semver): int", ONE, special_compare),
    ("semver>isGreaterThan(semver): bool", ONE, special_greater),
    ("semver>isLessThan(semver): bool", ONE, special_less),
    ("format.named(string): optional(format)", ONE, named_format),
    // The pattern is assumed to be long, whatever the format is.
    (
        "format>validate(string): optional(list(string))",
        Cost::Fixed(32),
        validate,
    ),
];

/// A range of addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cidr {
    pub address: IpAddr,
    length: u8,
}

fn bits(address: IpAddr) -> (u128, u8) {
    match address {
        IpAddr::V4(address) => (u128::from(address.to_bits()) << 96, 32),
        IpAddr::V6(address) => (address.to_bits(), 128),
    }
}

/// Upstream refuses addresses of version 4 in the form of version 6.
fn parse_address(text: &str) -> Option<IpAddr> {
    let address = text.parse().ok()?;
    let is_mapped = matches!(address, IpAddr::V6(address) if address.to_ipv4_mapped().is_some());
    (!is_mapped).then_some(address)
}

impl Cidr {
    fn parse(text: &str) -> Option<Self> {
        let (address, length) = text.split_once('/')?;
        let address = parse_address(address)?;
        let is_plain =
            length.bytes().all(|digit| digit.is_ascii_digit()) && !length.starts_with('0');
        if !is_plain && length != "0" {
            return None;
        }
        let length = length.parse().ok()?;
        (length <= bits(address).1).then_some(Self { address, length })
    }

    fn contains(&self, address: IpAddr) -> bool {
        let ((own, count), (other, other_count)) = (bits(self.address), bits(address));
        let mask = u128::MAX.checked_shl(128 - u32::from(self.length));
        count == other_count && (own ^ other) & mask.unwrap_or(0) == 0
    }

    fn masked(&self) -> Self {
        let mask = u128::MAX.checked_shl(128 - u32::from(self.length));
        let masked = bits(self.address).0 & mask.unwrap_or(0);
        let address = match self.address {
            IpAddr::V4(_) => IpAddr::V4(((masked >> 96) as u32).into()),
            IpAddr::V6(_) => IpAddr::V6(masked.into()),
        };
        Self { address, ..*self }
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.address, self.length)
    }
}

/// A URL whose parts can be read.
#[derive(Debug, Default)]
pub(crate) struct Url {
    pub text: String,
    scheme: String,
    host: String,
    /// With escaped characters.
    path: String,
    query: String,
}

/// Split a host and its port. `None` if one of them is not valid.
fn split_port(host: &str) -> Option<(&str, &str)> {
    let (name, port) = match host.strip_prefix('[') {
        Some(rest) => {
            let (address, port) = rest.split_once(']')?;
            let bare = address.split_once("%25").map_or(address, |(bare, _)| bare);
            bare.parse::<std::net::Ipv6Addr>().ok()?;
            (address, port)
        }
        None => host.split_at(host.find(':').unwrap_or(host.len())),
    };
    let port = match port.strip_prefix(':') {
        Some(port) => port,
        None if port.is_empty() => port,
        None => return None,
    };
    port.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then_some((name, port))
}

/// Escape the characters that a path cannot have, like Go.
fn escape_path(path: &str) -> Option<String> {
    let bytes = text::unescape(path)?;
    let escape = |is_plain: fn(u8) -> bool| {
        let mut result = String::with_capacity(bytes.len());
        for byte in &bytes {
            if is_plain(*byte) {
                result.push(char::from(*byte));
            } else {
                // Writing to a text cannot fail.
                let _ = fmt::Write::write_fmt(&mut result, format_args!("%{byte:02X}"));
            }
        }
        result
    };
    let default = escape(|byte| byte.is_ascii_alphanumeric() || b"-_.~$&+,/:;=@".contains(&byte));
    // Somebody can escape more or less than necessary.
    let is_valid = path
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.~$&+,/:;=@!'()*[]%".contains(&byte));
    Some(if is_valid { path.to_owned() } else { default })
}

impl Url {
    /// Read an absolute URL or an absolute path. Go does this twice, first to find mistakes as in a
    /// request, which has no fragment, and then without the fragment.
    fn parse(text: &str) -> Option<Self> {
        Self::parse_part(text, true)?;
        let (rest, fragment) = text.split_once('#').unwrap_or((text, ""));
        text::unescape(fragment)?;
        let url = Self::parse_part(rest, false)?;
        Some(Self {
            text: text.to_owned(),
            ..url
        })
    }

    fn parse_part(text: &str, is_request: bool) -> Option<Self> {
        if text.bytes().any(|byte| byte.is_ascii_control()) || (text.is_empty() && is_request) {
            return None;
        }
        let is_scheme = |scheme: &str| {
            scheme.starts_with(|first: char| first.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
        };
        let (scheme, rest) = match text.split_once(':') {
            Some(("", _)) => return None,
            Some((scheme, rest)) if is_scheme(scheme) => (scheme.to_ascii_lowercase(), rest),
            _ => (String::new(), text),
        };
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let mut url = Self {
            scheme,
            query: query.to_owned(),
            ..Self::default()
        };
        if !rest.starts_with('/') && rest != "*" {
            // Something like mailto: has no parts.
            return (!url.scheme.is_empty() || !is_request).then_some(url);
        }
        let has_host = !url.scheme.is_empty() || (!is_request && !rest.starts_with("///"));
        let (host, path) = match rest.strip_prefix("//") {
            Some(rest) if has_host => rest.split_at(rest.find('/').unwrap_or(rest.len())),
            _ => ("", rest),
        };
        let (user, host) = host.rsplit_once('@').unwrap_or(("", host));
        let is_user =
            |byte: u8| byte.is_ascii_alphanumeric() || b"-._:~!$&'()*+,;=%@".contains(&byte);
        let is_host =
            |byte: u8| byte.is_ascii_alphanumeric() || b"-_.~!$&'()*+,;=:[]<>\"%".contains(&byte);
        if !user.bytes().all(is_user)
            || text::unescape(user).is_none()
            || !host.bytes().all(|byte| !byte.is_ascii() || is_host(byte))
        {
            return None;
        }
        split_port(host)?;
        let is_address = host.starts_with('[');
        let bytes = text::unescape(host)?;
        // Only characters outside of ASCII can be escaped in a name.
        if !is_address
            && bytes.iter().filter(|byte| byte.is_ascii()).count() + 3 * host.matches('%').count()
                != host.bytes().filter(u8::is_ascii).count()
        {
            return None;
        }
        url.host = String::from_utf8_lossy(&bytes).into_owned();
        url.path = if path == "*" {
            path.to_owned()
        } else {
            escape_path(path)?
        };
        Some(url)
    }

    fn split_host(&self) -> (&str, &str) {
        let (name, port) = match self.host.rsplit_once(':') {
            Some((name, port)) if !port.contains(']') => (name, port),
            _ => (self.host.as_str(), ""),
        };
        (name.trim_start_matches('[').trim_end_matches(']'), port)
    }
}

fn to_url(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _)] = arguments else {
        return Err(wrong());
    };
    let url = Url::parse(text).map(|url| Value::Url(Arc::new(url)));
    url.ok_or_else(|| {
        Failure::new(format!(
            "URL parse error during conversion from string: {text}"
        ))
    })
}

fn is_url(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let is_valid = matches!(arguments, [Text(text, _)] if Url::parse(text).is_some());
    Ok(Value::Bool(is_valid))
}

fn url_part(arguments: &[Value], part: fn(&Url) -> &str) -> Result<Value, Failure> {
    match arguments {
        [Value::Url(url)] => Ok(Value::text(part(url))),
        _ => Err(wrong()),
    }
}

fn scheme(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    url_part(arguments, |url| &url.scheme)
}

fn host(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    url_part(arguments, |url| &url.host)
}

fn host_name(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    url_part(arguments, |url| url.split_host().0)
}

fn port(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    url_part(arguments, |url| url.split_host().1)
}

fn path(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    url_part(arguments, |url| &url.path)
}

fn query(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Value::Url(url)] = arguments else {
        return Err(wrong());
    };
    meter.charge(url.query.len() as u64 / 10)?;
    let mut parameters: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for parameter in url.query.split('&') {
        // Go does not accept semicolons, which were separators earlier.
        if parameter.is_empty() || parameter.contains(';') {
            continue;
        }
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let decode = |text: &str| {
            let bytes = text::unescape(&text.replace('+', " "))?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        };
        if let (Some(name), Some(value)) = (decode(name), decode(value)) {
            let values = parameters.entry(name).or_default();
            values.push(Value::text(value));
        }
    }
    let entries = parameters.into_iter();
    Ok(Value::map(entries.map(|(name, values)| {
        (Key::Text(name.into()), Value::list(values))
    })))
}

fn to_address(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _)] = arguments else {
        return Err(wrong());
    };
    let address = parse_address(text).map(Value::Ip);
    address.ok_or_else(|| Failure::new(format!("IP Address {text:?} parse error")))
}

fn is_address(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let is_valid = matches!(arguments, [Text(text, _)] if parse_address(text).is_some());
    Ok(Value::Bool(is_valid))
}

fn is_canonical(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _)] = arguments else {
        return Err(wrong());
    };
    let address = parse_address(text);
    let address =
        address.ok_or_else(|| Failure::new(format!("IP Address {text:?} parse error")))?;
    Ok(Value::Bool(address.to_string() == **text))
}

fn address(arguments: &[Value]) -> Result<IpAddr, Failure> {
    match arguments {
        [Value::Ip(address)] => Ok(*address),
        _ => Err(wrong()),
    }
}

fn family(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Int(if address(arguments)?.is_ipv4() { 4 } else { 6 }))
}

fn is_unspecified(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(address(arguments)?.is_unspecified()))
}

fn is_loopback(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(address(arguments)?.is_loopback()))
}

fn is_link_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_link_local(),
        IpAddr::V6(address) => address.is_unicast_link_local(),
    }
}

fn is_link_local_unicast(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(is_link_local(address(arguments)?)))
}

fn is_link_local_multicast(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Bool(match address(arguments)? {
        IpAddr::V4(address) => address.octets()[..3] == [224, 0, 0],
        IpAddr::V6(address) => address.segments()[0] & 0xff0f == 0xff02,
    }))
}

fn is_global_unicast(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let address = address(arguments)?;
    let is_broadcast = matches!(address, IpAddr::V4(address) if address.is_broadcast());
    let is_other = address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || is_link_local(address)
        || is_broadcast;
    Ok(Value::Bool(!is_other))
}

fn to_cidr(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _)] = arguments else {
        return Err(wrong());
    };
    let cidr = Cidr::parse(text).map(Value::Cidr);
    cidr.ok_or_else(|| Failure::new("network address parse error during conversion from string"))
}

fn is_cidr(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let is_valid = matches!(arguments, [Text(text, _)] if Cidr::parse(text).is_some());
    Ok(Value::Bool(is_valid))
}

fn cidr(arguments: &[Value]) -> Result<Cidr, Failure> {
    match arguments {
        [Value::Cidr(cidr), ..] => Ok(*cidr),
        _ => Err(wrong()),
    }
}

fn contains_address(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let cidr = cidr(arguments)?;
    let address = match arguments {
        [_, Value::Ip(address)] => *address,
        [_, other] => address(&[to_address(meter, std::slice::from_ref(other))?])?,
        _ => return Err(wrong()),
    };
    Ok(Value::Bool(cidr.contains(address)))
}

fn contains_cidr(meter: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let own = cidr(arguments)?;
    let other = match arguments {
        [_, Value::Cidr(other)] => *other,
        [_, other] => cidr(&[to_cidr(meter, std::slice::from_ref(other))?])?,
        _ => return Err(wrong()),
    };
    let is_inside = own.contains(other.address) && other.length >= own.length;
    Ok(Value::Bool(is_inside))
}

fn cidr_address(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Ip(cidr(arguments)?.address))
}

fn masked(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Value::Cidr(cidr(arguments)?.masked()))
}

fn prefix_length(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    Ok(Int(cidr(arguments)?.length.into()))
}

/// Write a key for the path of a JSON patch.
fn escape_key(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
    let [Text(text, _)] = arguments else {
        return Err(wrong());
    };
    Ok(Value::text(text.replace('~', "~0").replace('/', "~1")))
}

const ADDRESSES: &[Row] = &[
    ("jsonpatch.escapeKey(string): string", READ, escape_key),
    ("url(string): url", READ, to_url),
    ("isURL(string): bool", READ, is_url),
    ("url>getScheme(): string", ONE, scheme),
    ("url>getHost(): string", ONE, host),
    ("url>getHostname(): string", ONE, host_name),
    ("url>getPort(): string", ONE, port),
    ("url>getEscapedPath(): string", ONE, path),
    ("url>getQuery(): map(string, list(string))", ONE, query),
    ("ip(string): ip", READ, to_address),
    ("isIP(string): bool", READ, is_address),
    (
        "ip.isCanonical(string): bool",
        Cost::Read(0, 2),
        is_canonical,
    ),
    ("ip>family(): int", ONE, family),
    ("ip>isUnspecified(): bool", ONE, is_unspecified),
    ("ip>isLoopback(): bool", ONE, is_loopback),
    (
        "ip>isLinkLocalMulticast(): bool",
        ONE,
        is_link_local_multicast,
    ),
    ("ip>isLinkLocalUnicast(): bool", ONE, is_link_local_unicast),
    ("ip>isGlobalUnicast(): bool", ONE, is_global_unicast),
    ("cidr(string): cidr", READ, to_cidr),
    ("isCIDR(string): bool", READ, is_cidr),
    (
        "cidr>containsIP(ip): bool",
        Cost::Fixed(4),
        contains_address,
    ),
    (
        "cidr>containsIP(string): bool",
        Cost::Fixed(8),
        contains_address,
    ),
    (
        "cidr>containsCIDR(cidr): bool",
        Cost::Fixed(7),
        contains_cidr,
    ),
    (
        "cidr>containsCIDR(string): bool",
        Cost::Fixed(11),
        contains_cidr,
    ),
    ("cidr>ip(): ip", ONE, cidr_address),
    ("cidr>masked(): cidr", ONE, masked),
    ("cidr>prefixLength(): int", ONE, prefix_length),
];

/// Upstream limits expressions to two of these.
const CHECK: Cost = Cost::Fixed(350_000);

/// Functions of objects that the caller provides are found by their names.
macro_rules! host_functions {
    ($($function:ident: $name:literal),+ $(,)?) => {
        $(fn $function(_: &mut Meter, arguments: &[Value]) -> Result<Value, Failure> {
            match arguments {
                [Value::Host(host), rest @ ..] => {
                    host.call($name, rest).map_err(Failure::new)
                }
                _ => Err(wrong()),
            }
        })+
    };
}
host_functions!(
    host_path: "path",
    host_group: "group",
    host_service_account: "serviceAccount",
    host_resource: "resource",
    host_subresource: "subresource",
    host_namespace: "namespace",
    host_named: "name",
    host_check: "check",
    host_allowed: "allowed",
    host_reason: "reason",
    host_errored: "errored",
    host_error: "error",
    host_fields: "fieldSelector",
    host_labels: "labelSelector",
);

const AUTHORIZATION: &[Row] = &[
    ("authorizer>path(string): path_check", ONE, host_path),
    ("authorizer>group(string): group_check", ONE, host_group),
    (
        "authorizer>serviceAccount(string, string): authorizer",
        ONE,
        host_service_account,
    ),
    (
        "group_check>resource(string): resource_check",
        ONE,
        host_resource,
    ),
    (
        "resource_check>subresource(string): resource_check",
        ONE,
        host_subresource,
    ),
    (
        "resource_check>namespace(string): resource_check",
        ONE,
        host_namespace,
    ),
    (
        "resource_check>name(string): resource_check",
        ONE,
        host_named,
    ),
    (
        "resource_check>fieldSelector(string): resource_check",
        ONE,
        host_fields,
    ),
    (
        "resource_check>labelSelector(string): resource_check",
        ONE,
        host_labels,
    ),
    ("path_check>check(string): decision", CHECK, host_check),
    ("resource_check>check(string): decision", CHECK, host_check),
    ("decision>allowed(): bool", ONE, host_allowed),
    ("decision>reason(): string", ONE, host_reason),
    ("decision>errored(): bool", ONE, host_errored),
    ("decision>error(): string", ONE, host_error),
];

/// The zero for the sum of an empty list with items of a type.
pub(super) fn zero(kind: &Type) -> Value {
    match kind {
        Type::Uint => Value::Uint(0),
        Type::Double => Value::Double(0.0),
        Type::Duration => Value::Duration(SignedDuration::ZERO),
        _ => Int(0),
    }
}

/// The names of types that expressions can compare with `type()`.
pub(super) fn is_type_name(name: &str) -> bool {
    [
        "bool",
        "int",
        "uint",
        "double",
        "string",
        "bytes",
        "list",
        "map",
        "null_type",
        "type",
        "optional_type",
        "google.protobuf.Timestamp",
        "google.protobuf.Duration",
        "net.IP",
        "net.CIDR",
        "kubernetes.Quantity",
        "kubernetes.URL",
        "kubernetes.Semver",
        "kubernetes.NamedFormat",
    ]
    .contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_signatures_are_valid() {
        let all = [
            OPERATORS,
            BASIC,
            TIMES,
            TEXTS,
            LISTS,
            SETS,
            OPTIONALS,
            KUBERNETES,
            ADDRESSES,
            AUTHORIZATION,
        ];
        for (signature, ..) in all.into_iter().flatten() {
            let read = read_signature(signature);
            let (name, is_member, ..) = read.expect(signature);
            assert_eq!(is_member, signature.contains('>'), "{signature}");
            assert!(!find(name, is_member).is_empty(), "{signature}");
        }
        let forms = find("_[_]", false);
        assert_eq!(forms[1].parameters[0].to_string(), "map(A, B)");
        assert_eq!(forms[3].result.to_string(), "optional_type(B)");
    }

    #[test]
    fn quantities_are_exact() {
        let quantity = |text| Quantity::parse(text).expect(text).0;
        assert_eq!(quantity("1.5"), 1_500_000_000);
        assert_eq!(quantity("100m"), 100_000_000);
        assert_eq!(quantity("1Ki"), 1024 * BILLION);
        assert_eq!(quantity("0.5Gi"), (1 << 29) * BILLION);
        assert_eq!(quantity("-2e3"), -2000 * BILLION);
        assert_eq!(quantity("3E"), 3 * BILLION * BILLION * BILLION);
        assert_eq!(quantity("0.1n"), 1);
        for text in ["", "a", "1.2.3", "1Kii", "--1", "1e", "."] {
            assert!(Quantity::parse(text).is_none(), "{text}");
        }
    }
}
