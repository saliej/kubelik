//! Types of expressions, and how large their values can be.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// The size of something about which nothing is known.
pub(crate) const UNKNOWN: u64 = u64::MAX;

#[derive(Debug, Clone)]
pub(crate) enum Type {
    /// Anything. What is possible with it is only known when it is evaluated.
    Any(u64),
    Null,
    Bool,
    Int,
    Uint,
    Double,
    Text(u64),
    Bytes(u64),
    List(Arc<Item>, u64),
    Map(Arc<Type>, Arc<Type>, u64),
    Object(Arc<Object>),
    /// An object that the expression writes down, such as `Object.spec`. Its fields are not known.
    Created(Arc<str>),
    Optional(Arc<Type>),
    Timestamp,
    Duration,
    /// The type of a value.
    Kind,
    /// A type without fields that has functions, such as `kubernetes.Quantity`.
    Named(&'static str),
    /// Any type, but the same one wherever the letter occurs in a signature.
    Same(char),
}

/// The items of a list.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub kind: Type,
    pub merge: Merge,
}

/// Which items of a list are the same thing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Merge {
    #[default]
    Atomic,
    Set,
    /// These fields identify the item.
    By(Vec<Arc<str>>),
}

/// The type of an object with known fields.
#[derive(Debug, Default)]
pub(crate) struct Object {
    pub name: String,
    /// By the names that expressions use.
    pub fields: BTreeMap<Arc<str>, Field>,
}

#[derive(Debug)]
pub(crate) struct Field {
    /// The real name, which can contain characters that expressions do not allow.
    pub name: String,
    pub kind: Type,
}

impl Type {
    pub fn list(item: Self, size: u64) -> Self {
        let merge = Merge::Atomic;
        Self::List(Arc::new(Item { kind: item, merge }), size)
    }

    pub fn is_any(&self) -> bool {
        matches!(self, Self::Any(_))
    }

    /// How many characters, bytes, or items a value has at most.
    pub fn size(&self) -> u64 {
        match self {
            Self::Any(size)
            | Self::Text(size)
            | Self::Bytes(size)
            | Self::List(_, size)
            | Self::Map(_, _, size) => *size,
            Self::Optional(inner) => inner.size(),
            // Upstream does not count comparisons of objects in advance, so that rules like
            // `self == oldSelf` are possible. Their real costs are still limited.
            Self::Object(_) => 0,
            Self::Created(_) => UNKNOWN,
            _ => 1,
        }
    }

    pub fn with_size(self, size: u64) -> Self {
        match self {
            Self::Any(_) => Self::Any(size),
            Self::Text(_) => Self::Text(size),
            Self::Bytes(_) => Self::Bytes(size),
            Self::List(item, _) => Self::List(item, size),
            Self::Map(key, value, _) => Self::Map(key, value, size),
            other => other,
        }
    }

    /// A type that both have, with the larger size. `None` if there is only the type of anything.
    pub fn union(&self, other: &Self) -> Option<Self> {
        let size = self.size().max(other.size());
        Some(match (self, other) {
            // The items of an empty list.
            (Self::Any(0), other) | (other, Self::Any(0)) => other.clone().with_size(size),
            (Self::Any(_), _) | (_, Self::Any(_)) => Self::Any(size),
            (Self::List(one, _), Self::List(two, _)) => {
                let item = Item {
                    kind: one.kind.union(&two.kind)?,
                    merge: one.merge.clone(),
                };
                Self::List(Arc::new(item), size)
            }
            (Self::Map(key, value, _), Self::Map(other_key, other_value, _)) => Self::Map(
                Arc::new(key.union(other_key)?),
                Arc::new(value.union(other_value)?),
                size,
            ),
            (Self::Optional(one), Self::Optional(two)) => Self::Optional(Arc::new(one.union(two)?)),
            (Self::Null, nullable) | (nullable, Self::Null) if nullable.is_nullable() => {
                nullable.clone()
            }
            (Self::Object(one), Self::Object(two)) if Arc::ptr_eq(one, two) => self.clone(),
            (Self::Named(one), Self::Named(two)) if one == two => self.clone(),
            (Self::Same(one), Self::Same(two)) if one == two => self.clone(),
            (Self::Created(one), Self::Created(two)) if one == two => self.clone(),
            (Self::Object(_) | Self::Created(_) | Self::Named(_) | Self::Same(_), _) => {
                return None;
            }
            _ if std::mem::discriminant(self) == std::mem::discriminant(other) => {
                self.clone().with_size(size)
            }
            _ => return None,
        })
    }

    fn is_nullable(&self) -> bool {
        matches!(
            self,
            Self::Null
                | Self::Object(_)
                | Self::Created(_)
                | Self::Named(_)
                | Self::Optional(_)
                | Self::Timestamp
                | Self::Duration
        )
    }

    /// Whether a value of another type can be used for this one. Remembers what the letters stand
    /// for.
    pub fn accepts(&self, other: &Self, letters: &mut BTreeMap<char, Self>) -> bool {
        match (self, other) {
            (Self::Same(letter), _) => {
                let known = letters.get(letter);
                match known.map_or_else(|| Some(other.clone()), |known| known.union(other)) {
                    Some(kind) => {
                        letters.insert(*letter, kind);
                        true
                    }
                    None => false,
                }
            }
            (Self::Any(_), _) | (_, Self::Any(_)) => true,
            (Self::List(one, _), Self::List(two, _)) => one.kind.accepts(&two.kind, letters),
            (Self::Map(key, value, _), Self::Map(other_key, other_value, _)) => {
                key.accepts(other_key, letters) && value.accepts(other_value, letters)
            }
            (Self::Optional(one), Self::Optional(two)) => one.accepts(two, letters),
            _ => self.union(other).is_some(),
        }
    }

    /// Replace the letters by what they stand for.
    pub fn resolve(&self, letters: &BTreeMap<char, Self>) -> Self {
        match self {
            Self::Same(letter) => letters.get(letter).cloned().unwrap_or(Self::Any(UNKNOWN)),
            Self::List(item, size) => {
                let kind = item.kind.resolve(letters);
                let merge = item.merge.clone();
                Self::List(Arc::new(Item { kind, merge }), *size)
            }
            Self::Map(key, value, size) => Self::Map(
                Arc::new(key.resolve(letters)),
                Arc::new(value.resolve(letters)),
                *size,
            ),
            Self::Optional(inner) => Self::Optional(Arc::new(inner.resolve(letters))),
            other => other.clone(),
        }
    }

    /// Read a type of a signature, such as `list(T)`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some((name, inner)) = text.strip_suffix(')').and_then(|text| text.split_once('(')) {
            return Some(match name {
                "list" => Self::list(Self::parse(inner)?, UNKNOWN),
                "optional" => Self::Optional(Arc::new(Self::parse(inner)?)),
                "map" => {
                    let (key, value) = inner.split_once(',')?;
                    let (key, value) = (Self::parse(key)?, Self::parse(value)?);
                    Self::Map(Arc::new(key), Arc::new(value), UNKNOWN)
                }
                _ => return None,
            });
        }
        Some(match text {
            "dyn" => Self::Any(UNKNOWN),
            "null" => Self::Null,
            "bool" => Self::Bool,
            "int" => Self::Int,
            "uint" => Self::Uint,
            "double" => Self::Double,
            "string" => Self::Text(UNKNOWN),
            "bytes" => Self::Bytes(UNKNOWN),
            "timestamp" => Self::Timestamp,
            "duration" => Self::Duration,
            "type" => Self::Kind,
            "quantity" => Self::Named("kubernetes.Quantity"),
            "url" => Self::Named("kubernetes.URL"),
            "ip" => Self::Named("net.IP"),
            "cidr" => Self::Named("net.CIDR"),
            "format" => Self::Named("kubernetes.NamedFormat"),
            "semver" => Self::Named("kubernetes.Semver"),
            "authorizer" => Self::Named("kubernetes.authorization.Authorizer"),
            "path_check" => Self::Named("kubernetes.authorization.PathCheck"),
            "group_check" => Self::Named("kubernetes.authorization.GroupCheck"),
            "resource_check" => Self::Named("kubernetes.authorization.ResourceCheck"),
            "decision" => Self::Named("kubernetes.authorization.Decision"),
            _ => {
                let mut letters = text.chars();
                let letter = letters.next().filter(char::is_ascii_uppercase)?;
                letters.next().is_none().then_some(Self::Same(letter))?
            }
        })
    }

    /// Whether a value has this type, without looking at what it contains.
    pub fn fits(&self, value: &super::Value) -> bool {
        use super::Value;
        match (self, value) {
            (Self::Any(_) | Self::Same(_), _)
            | (Self::Null, Value::Null)
            | (Self::Bool, Value::Bool(_))
            | (Self::Int, Value::Int(_))
            | (Self::Uint, Value::Uint(_))
            | (Self::Double, Value::Double(_))
            | (Self::Text(_), Value::Text(..))
            | (Self::Bytes(_), Value::Bytes(_))
            | (Self::List(..), Value::List(_))
            | (Self::Map(..) | Self::Object(_) | Self::Created(_), Value::Map(_))
            | (Self::Optional(_), Value::Optional(_))
            | (Self::Timestamp, Value::Timestamp(_))
            | (Self::Duration, Value::Duration(_))
            | (Self::Kind, Value::Type(_)) => true,
            (Self::Named(name), value) => value.type_name() == *name,
            _ => false,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Any(_) => "dyn",
            Self::Null => "null",
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Uint => "uint",
            Self::Double => "double",
            Self::Text(_) => "string",
            Self::Bytes(_) => "bytes",
            Self::Timestamp => "timestamp",
            Self::Duration => "duration",
            Self::Kind => "type",
            Self::Named(name) => name,
            Self::Object(object) => &object.name,
            Self::Created(name) => name,
            Self::Same(letter) => return write!(formatter, "{letter}"),
            Self::List(item, _) => return write!(formatter, "list({})", item.kind),
            Self::Map(key, value, _) => return write!(formatter, "map({key}, {value})"),
            Self::Optional(inner) => return write!(formatter, "optional_type({inner})"),
        };
        formatter.write_str(name)
    }
}
