//! Values that expressions work with.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::IpAddr;
use std::sync::Arc;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value as Json;

use super::Failure;
use super::library::{Cidr, Format, Quantity, Url};
use super::types::{Merge, Type};

/// Comparisons end after this, because lists can contain the same long list many times. This costs
/// more than any evaluation may.
const MAX_COMPARED: u64 = 20 * super::CALL_LIMIT;

#[derive(Debug, Clone)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    /// A text, and the number of its characters.
    Text(Arc<str>, usize),
    Bytes(Arc<[u8]>),
    List(Arc<List>),
    Map(Arc<BTreeMap<Key, Value>>),
    Timestamp(Timestamp),
    Duration(SignedDuration),
    /// The type of a value.
    Type(Arc<str>),
    Optional(Option<Arc<Value>>),
    Quantity(Quantity),
    Url(Arc<Url>),
    Ip(IpAddr),
    Cidr(Cidr),
    Format(&'static Format),
    Version(Arc<semver::Version>),
    /// Something that only the caller knows.
    Host(Arc<dyn Host>),
}

/// An object of the program that evaluates an expression.
pub(crate) trait Host: std::fmt::Debug + Send + Sync {
    fn type_name(&self) -> &'static str;
    fn call(&self, function: &str, arguments: &[Value]) -> Result<Value, String>;
    fn field(&self, name: &str) -> Result<Value, Failure> {
        Err(Failure::Error(format!("no such key: {name}")))
    }
}

#[derive(Debug)]
pub(crate) struct List {
    pub items: Vec<Value>,
    /// Which items are the same thing. This decides about equality and sums.
    pub merge: Merge,
}

/// The key of a map.
#[derive(Debug, Clone)]
pub(crate) enum Key {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Text(Arc<str>),
}

impl Key {
    pub fn new(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Bool(value) => Self::Bool(*value),
            Value::Int(value) => Self::Int(*value),
            Value::Uint(value) => Self::Uint(*value),
            Value::Text(value, _) => Self::Text(value.clone()),
            #[expect(clippy::cast_possible_truncation, reason = "the fraction is zero")]
            Value::Double(value) if value.fract() == 0.0 && value.abs() < 9e18 => {
                Self::Int(*value as i64)
            }
            _ => return None,
        })
    }

    pub fn value(&self) -> Value {
        match self {
            Self::Bool(value) => Value::Bool(*value),
            Self::Int(value) => Value::Int(*value),
            Self::Uint(value) => Value::Uint(*value),
            Self::Text(value) => Value::text(value.clone()),
        }
    }

    /// Numbers are the same with and without a sign.
    fn order(&self) -> (u8, i128, &str) {
        match self {
            Self::Bool(value) => (0, i128::from(*value), ""),
            Self::Int(value) => (1, i128::from(*value), ""),
            Self::Uint(value) => (1, i128::from(*value), ""),
            Self::Text(value) => (2, 0, value),
        }
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.order() == other.order()
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order().cmp(&other.order())
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.equals(other, &mut 0)
    }
}

impl Value {
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        let count = text.chars().count();
        Self::Text(text, count)
    }

    pub fn list(items: Vec<Self>) -> Self {
        let merge = Merge::Atomic;
        Self::List(Arc::new(List { items, merge }))
    }

    pub fn map(entries: impl IntoIterator<Item = (Key, Self)>) -> Self {
        Self::Map(Arc::new(entries.into_iter().collect()))
    }

    pub fn some(value: Self) -> Self {
        Self::Optional(Some(Arc::new(value)))
    }

    /// The field of an object.
    pub fn field(&self, name: &Arc<str>) -> Option<&Self> {
        match self {
            Self::Map(fields) => fields.get(&Key::Text(name.clone())),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &str {
        match self {
            Self::Null => "null_type",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Uint(_) => "uint",
            Self::Double(_) => "double",
            Self::Text(..) => "string",
            Self::Bytes(_) => "bytes",
            Self::List(_) => "list",
            Self::Map(_) => "map",
            Self::Timestamp(_) => "google.protobuf.Timestamp",
            Self::Duration(_) => "google.protobuf.Duration",
            Self::Type(_) => "type",
            Self::Optional(_) => "optional_type",
            Self::Quantity(_) => "kubernetes.Quantity",
            Self::Url(_) => "kubernetes.URL",
            Self::Ip(_) => "net.IP",
            Self::Cidr(_) => "net.CIDR",
            Self::Format(_) => "kubernetes.NamedFormat",
            Self::Version(_) => "kubernetes.Semver",
            Self::Host(host) => host.type_name(),
        }
    }

    /// How large a value is, for the cost of working with it.
    pub fn size(&self) -> u64 {
        match self {
            Self::Text(_, count) => *count as u64,
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::List(list) => list.items.len() as u64,
            Self::Map(entries) => entries.len() as u64,
            Self::Optional(Some(value)) => value.size(),
            Self::Ip(IpAddr::V4(_)) => 4,
            Self::Ip(IpAddr::V6(_)) => 16,
            Self::Cidr(cidr) => {
                if cidr.address.is_ipv4() {
                    4
                } else {
                    16
                }
            }
            _ => 1,
        }
    }

    /// Whether both are the same. Counts what was compared, in the unit of sizes.
    pub fn equals(&self, other: &Self, compared: &mut u64) -> bool {
        *compared += self.size().min(other.size()).max(1);
        if *compared > MAX_COMPARED {
            return false;
        }
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(one), Self::Bool(other)) => one == other,
            (Self::Text(one, _), Self::Text(other, _)) => one == other,
            (Self::Bytes(one), Self::Bytes(other)) => one == other,
            (Self::Timestamp(one), Self::Timestamp(other)) => one == other,
            (Self::Duration(one), Self::Duration(other)) => one == other,
            (Self::Type(one), Self::Type(other)) => one == other,
            (Self::Quantity(one), Self::Quantity(other)) => one == other,
            (Self::Url(one), Self::Url(other)) => one.text == other.text,
            (Self::Ip(one), Self::Ip(other)) => one == other,
            (Self::Cidr(one), Self::Cidr(other)) => one == other,
            (Self::Version(one), Self::Version(other)) => {
                one.cmp_precedence(other) == Ordering::Equal
            }
            (Self::Format(one), Self::Format(other)) => one.name == other.name,
            (Self::Optional(one), Self::Optional(other)) => match (one, other) {
                (Some(one), Some(other)) => one.equals(other, compared),
                (one, other) => one.is_none() && other.is_none(),
            },
            (Self::List(one), Self::List(other)) => one.equals(other, compared),
            (Self::Map(one), Self::Map(other)) => {
                one.len() == other.len()
                    && one.iter().all(|(key, value)| {
                        let other = other.get(key);
                        other.is_some_and(|other| value.equals(other, compared))
                    })
            }
            _ => compare_numbers(self, other) == Some(Ordering::Equal),
        }
    }

    /// The order of two values. `None` if they have none.
    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Bool(one), Self::Bool(other)) => Some(one.cmp(other)),
            (Self::Text(one, _), Self::Text(other, _)) => Some(one.cmp(other)),
            (Self::Bytes(one), Self::Bytes(other)) => Some(one.cmp(other)),
            (Self::Timestamp(one), Self::Timestamp(other)) => Some(one.cmp(other)),
            (Self::Duration(one), Self::Duration(other)) => Some(one.cmp(other)),
            _ => compare_numbers(self, other),
        }
    }

    /// Whether a value is the empty one of its type.
    pub fn is_zero(&self) -> bool {
        match self {
            Self::Null | Self::Optional(None) => true,
            Self::Bool(value) => !value,
            Self::Int(value) => *value == 0,
            Self::Uint(value) => *value == 0,
            Self::Double(value) => *value == 0.0,
            Self::Text(..) | Self::Bytes(_) | Self::List(_) | Self::Map(_) => self.size() == 0,
            Self::Duration(value) => value.is_zero(),
            Self::Timestamp(value) => *value == Timestamp::UNIX_EPOCH,
            _ => false,
        }
    }

    /// The value as an expression, for messages.
    pub fn describe(&self) -> String {
        match self {
            Self::Null => "null".to_owned(),
            Self::Text(text, _) => format!("{text:?}"),
            other => other.convert_to_text().unwrap_or_default(),
        }
    }

    /// What `string()` makes of a value.
    pub fn convert_to_text(&self) -> Option<String> {
        Some(match self {
            Self::Bool(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Uint(value) => value.to_string(),
            Self::Double(value) => format_double(*value),
            Self::Text(text, _) => text.to_string(),
            Self::Bytes(bytes) => String::from_utf8(bytes.to_vec()).ok()?,
            Self::Timestamp(value) => value.to_string(),
            Self::Duration(value) => format_duration(*value),
            Self::Type(name) => name.to_string(),
            Self::Ip(address) => address.to_string(),
            Self::Cidr(cidr) => cidr.to_string(),
            _ => return None,
        })
    }

    /// Read JSON without knowing its type.
    pub fn from_json(json: &Json) -> Self {
        match json {
            Json::Null => Self::Null,
            Json::Bool(value) => Self::Bool(*value),
            Json::Number(number) => match (number.as_i64(), number.as_f64()) {
                (Some(number), _) => Self::Int(number),
                (None, number) => Self::Double(number.unwrap_or(f64::NAN)),
            },
            Json::String(text) => Self::text(text.as_str()),
            Json::Array(items) => Self::list(items.iter().map(Self::from_json).collect()),
            Json::Object(fields) => {
                let fields = fields.iter();
                Self::map(fields.map(|(key, value)| (Key::Text(key.as_str().into()), value.into())))
            }
        }
    }

    /// Read JSON that has a certain type.
    pub fn typed(json: &Json, kind: &Type) -> Self {
        match (kind, json) {
            (_, Json::Null) => Self::Null,
            (Type::Double, Json::Number(number)) => {
                Self::Double(number.as_f64().unwrap_or(f64::NAN))
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "the schema allows no fraction"
            )]
            (Type::Int, Json::Number(number)) if !number.is_i64() => {
                Self::Int(number.as_f64().unwrap_or(f64::NAN) as i64)
            }
            (Type::Timestamp, Json::String(text)) => {
                let time = super::library::parse_time(text);
                let time =
                    time.or_else(|| super::library::parse_time(&format!("{text}T00:00:00Z")));
                time.map_or_else(|| Self::from_json(json), Self::Timestamp)
            }
            (Type::Duration, Json::String(text)) => super::library::parse_duration(text)
                .map_or_else(|| Self::from_json(json), Self::Duration),
            (Type::Bytes(_), Json::String(text)) => match BASE64_STANDARD.decode(text) {
                Ok(bytes) => Self::Bytes(bytes.into()),
                Err(_) => Self::from_json(json),
            },
            (Type::List(item, _), Json::Array(items)) => {
                let items = items.iter().map(|value| Self::typed(value, &item.kind));
                Self::List(Arc::new(List {
                    items: items.collect(),
                    merge: item.merge.clone(),
                }))
            }
            (Type::Map(_, value, _), Json::Object(fields)) => {
                let fields = fields.iter();
                Self::map(
                    fields.map(|(key, json)| {
                        (Key::Text(key.as_str().into()), Self::typed(json, value))
                    }),
                )
            }
            (Type::Object(object), Json::Object(fields)) => {
                let fields = object.fields.iter().filter_map(|(name, field)| {
                    let json = fields.get(&field.name)?;
                    Some((Key::Text(name.clone()), Self::typed(json, &field.kind)))
                });
                Self::map(fields)
            }
            _ => Self::from_json(json),
        }
    }

    /// The value as JSON, if it has a form there. `limit` is how many bytes it can have, because
    /// lists can contain the same long list many times.
    pub fn to_json(&self, limit: &mut usize) -> Result<Json, Failure> {
        let mut spend = |bytes: usize| {
            *limit = limit.checked_sub(bytes).ok_or(Failure::Limit)?;
            Ok::<_, Failure>(())
        };
        spend(1)?;
        Ok(match self {
            Self::Null => Json::Null,
            Self::Bool(value) => (*value).into(),
            Self::Int(value) => (*value).into(),
            Self::Uint(value) => (*value).into(),
            Self::Double(value) => serde_json::Number::from_f64(*value)
                .ok_or_else(|| Failure::new("the number has no form in JSON"))?
                .into(),
            Self::Bytes(bytes) => {
                spend(bytes.len())?;
                BASE64_STANDARD.encode(bytes).into()
            }
            Self::List(list) => {
                let items = list.items.iter().map(|item| item.to_json(limit));
                items.collect::<Result<Vec<_>, _>>()?.into()
            }
            Self::Map(entries) => {
                let mut fields = serde_json::Map::new();
                for (key, value) in entries.iter() {
                    let Key::Text(key) = key else {
                        return Err(Failure::new("the keys of maps must be strings"));
                    };
                    *limit = limit.checked_sub(key.len()).ok_or(Failure::Limit)?;
                    fields.insert(key.to_string(), value.to_json(limit)?);
                }
                fields.into()
            }
            other => {
                let text = other.convert_to_text().ok_or_else(|| {
                    Failure::new(format!("{} has no form in JSON", other.type_name()))
                })?;
                spend(text.len())?;
                text.into()
            }
        })
    }
}

impl From<&Json> for Value {
    fn from(json: &Json) -> Self {
        Self::from_json(json)
    }
}

impl List {
    /// Whether two items are the same thing in a list whose order has no meaning.
    fn is_same(&self, one: &Value, other: &Value, compared: &mut u64) -> bool {
        match &self.merge {
            Merge::Atomic | Merge::Set => one.equals(other, compared),
            Merge::By(keys) => {
                *compared += 1;
                keys.iter()
                    .all(|key| match (one.field(key), other.field(key)) {
                        (Some(one), Some(other)) => one.equals(other, compared),
                        (one, other) => one.is_none() && other.is_none(),
                    })
            }
        }
    }

    fn equals(&self, other: &Self, compared: &mut u64) -> bool {
        if self.items.len() != other.items.len() {
            return false;
        }
        if self.merge == Merge::Atomic {
            let mut pairs = self.items.iter().zip(&other.items);
            return pairs.all(|(one, other)| one.equals(other, compared));
        }
        // The order does not matter.
        self.items.iter().all(|item| {
            let mut others = other.items.iter();
            let other = others.find(|other| self.is_same(item, other, compared));
            other.is_some_and(|other| self.merge == Merge::Set || item.equals(other, compared))
        })
    }

    /// The items of both lists. In lists without an order, an item replaces the same one.
    pub fn join(&self, other: &Self, compared: &mut u64) -> Self {
        let mut items = self.items.clone();
        if self.merge == Merge::Atomic {
            items.extend(other.items.iter().cloned());
        } else {
            for item in &other.items {
                if *compared > MAX_COMPARED {
                    break;
                }
                let mut existing = items.iter_mut();
                match existing.find(|existing| self.is_same(existing, item, compared)) {
                    Some(existing) => *existing = item.clone(),
                    None => items.push(item.clone()),
                }
            }
        }
        Self {
            items,
            merge: self.merge.clone(),
        }
    }
}

fn compare_numbers(one: &Value, other: &Value) -> Option<Ordering> {
    let whole = |value: &Value| match value {
        Value::Int(value) => Some(i128::from(*value)),
        Value::Uint(value) => Some(i128::from(*value)),
        _ => None,
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "large numbers are handled below"
    )]
    let double = |value: &Value| match value {
        Value::Double(value) => Some(*value),
        other => whole(other).map(|value| value as f64),
    };
    if let (Some(one), Some(other)) = (whole(one), whole(other)) {
        return Some(one.cmp(&other));
    }
    let order = double(one)?.partial_cmp(&double(other)?)?;
    if order != Ordering::Equal {
        return Some(order);
    }
    // Large numbers are rounded, so that different ones can look the same.
    #[expect(clippy::cast_possible_truncation, reason = "saturates")]
    match (one, other, whole(one), whole(other)) {
        (_, Value::Double(other), Some(one), _) => Some(one.cmp(&(*other as i128))),
        (Value::Double(one), _, _, Some(other)) => Some((*one as i128).cmp(&other)),
        _ => Some(order),
    }
}

/// Like Go, with an exponent for large and small numbers.
pub(super) fn format_double(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number.is_infinite() {
        return if number > 0.0 { "+Inf" } else { "-Inf" }.to_owned();
    }
    let scientific = format!("{number:e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let count = digits.chars().filter(char::is_ascii_digit).count();
    let limit = 21.min(count.max(6));
    if exponent < -4 || exponent >= i32::try_from(limit).unwrap_or(6).max(6) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{digits}e{sign}{:02}", exponent.abs());
    }
    number.to_string()
}

fn format_duration(duration: SignedDuration) -> String {
    let nanoseconds = duration.as_nanos();
    let (whole, rest) = (
        nanoseconds.abs() / 1_000_000_000,
        nanoseconds.abs() % 1_000_000_000,
    );
    let mut text = String::new();
    if nanoseconds < 0 {
        text.push('-');
    }
    text += &whole.to_string();
    if rest != 0 {
        let mut fraction = String::new();
        // Writing to a text cannot fail.
        let _ = write!(fraction, "{rest:09}");
        text.push('.');
        text += fraction.trim_end_matches('0');
    }
    text + "s"
}
