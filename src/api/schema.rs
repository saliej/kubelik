//! The fields of all API types, as `proto/README.md` describes them.

use std::collections::HashMap;
use std::sync::LazyLock;

const FILES: [&str; 2] = [
    include_str!("../../proto/kubernetes.txt"),
    include_str!("../../proto/kubelik.txt"),
];

/// The fields of all messages by name.
static MESSAGES: LazyLock<HashMap<&str, Vec<Field>>> = LazyLock::new(|| {
    let lines = FILES.into_iter().flat_map(str::lines);
    lines
        .filter_map(|line| {
            let mut words = line.split(' ');
            Some((words.next()?, words.filter_map(Field::parse).collect()))
        })
        .collect()
});

pub(crate) struct Field {
    pub number: u64,
    pub name: &'static str,
    pub presence: Presence,
    pub container: Container,
    /// The name of a message or of a simple type.
    pub kind: &'static str,
    pub merge: Merge,
}

/// What a zero or an empty text means.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    Always,
    /// Clients also send fields that have no value.
    OmitEmpty,
    Pointer,
    /// The fields of the message belong to the message around it.
    Inline,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Container {
    One,
    List,
    Map,
    /// A map whose values are lists.
    MapOfLists,
}

/// Which parts of a field can have different owners.
pub(crate) enum Merge {
    /// The fields of messages and the entries of maps. Lists have one owner.
    Usual,
    /// Everything has the same owner.
    Atomic,
    /// Each value of a list.
    Set,
    /// Each message in a list. These fields, which can have a default, tell them apart.
    By(Vec<(&'static str, Option<&'static str>)>),
}

impl Field {
    fn parse(text: &'static str) -> Option<Self> {
        let mut parts = text.split(':');
        Some(Self {
            number: parts.next()?.parse().ok()?,
            name: parts.next()?,
            presence: match parts.next()? {
                "always" => Presence::Always,
                "omitempty" => Presence::OmitEmpty,
                "pointer" => Presence::Pointer,
                "inline" => Presence::Inline,
                _ => return None,
            },
            container: match parts.next()? {
                "one" => Container::One,
                "list" => Container::List,
                "map" => Container::Map,
                "mapitems" => Container::MapOfLists,
                _ => return None,
            },
            kind: parts.next()?,
            merge: match parts.next() {
                None => Merge::Usual,
                Some("atomic") => Merge::Atomic,
                Some("set") => Merge::Set,
                Some(other) => {
                    let keys = other.strip_prefix("by=")?.split(',');
                    let keys = keys.map(|key| match key.split_once('=') {
                        Some((key, default)) => (key, Some(default)),
                        None => (key, None),
                    });
                    Merge::By(keys.collect())
                }
            },
        })
    }
}

/// The name of the message for a type. It does not have to exist.
pub(crate) fn message_name(group: &str, version: &str, kind: &str) -> String {
    let package = match group.split('.').next().unwrap_or_default() {
        "" => "core",
        package => package,
    };
    match version {
        "v1" => format!("{package}.{kind}"),
        _ => format!("{package}{version}.{kind}"),
    }
}

/// The fields of a message.
pub(crate) fn fields(message: &str) -> Option<&'static [Field]> {
    MESSAGES.get(message).map(Vec::as_slice)
}

/// The name of a message that exists.
pub(super) fn name(message: &str) -> Option<&'static str> {
    MESSAGES.get_key_value(message).map(|(name, _)| *name)
}

/// Find a field by its name in JSON.
pub(super) fn find(message: &str, name: &str) -> Option<&'static Field> {
    fields(message)?.iter().find_map(|field| {
        if field.presence == Presence::Inline {
            find(field.kind, name)
        } else {
            (field.name == name).then_some(field)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_types_in_the_schema_are_known() {
        let scalars = [
            "string",
            "int",
            "bool",
            "bytes",
            "quantity",
            "intorstring",
            "raw",
            "duration",
            "time",
            "microtime",
            "float",
            "schemaorarray",
            "schemaorbool",
            "schemaorstrings",
        ];
        for line in FILES.into_iter().flat_map(str::lines) {
            let (name, fields) = line.split_once(' ').unwrap_or((line, ""));
            assert_eq!(MESSAGES[name].len(), fields.split_whitespace().count());
        }
        for (name, fields) in MESSAGES.iter() {
            for field in fields {
                let is_known = scalars.contains(&field.kind) || MESSAGES.contains_key(field.kind);
                assert!(is_known, "{name}.{}", field.name);
                let Merge::By(keys) = &field.merge else {
                    continue;
                };
                for (key, _) in keys {
                    assert!(find(field.kind, key).is_some(), "{name}.{}", field.name);
                }
            }
        }
    }

    #[test]
    fn all_resources_have_a_schema() {
        let others = super::super::resource::OTHER_VERSIONS.into_iter();
        for resource in super::super::RESOURCES.into_iter().chain(others) {
            let version = resource.version();
            let name = message_name(resource.group, version, resource.kind);
            assert!(fields(&name).is_some(), "{name}");
        }
    }
}
