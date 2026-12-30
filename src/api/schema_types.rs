//! The types that objects have in expressions, according to the schemas of the server.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::custom::Types;
use super::schema::{self, Container, Presence};
use super::structural::{self, IDENTITY, Kind, Others, Schema};
use super::validations::escape;
use super::{ApiError, Resource, rules::Rules};
use crate::cel::{Field, Item, Merge, Object, Type, UNKNOWN};

const METADATA: &str = "meta.ObjectMeta";
const TEXT: Type = Type::Text(UNKNOWN);

/// The type of whole objects.
pub(super) fn object_type(resource: &'static Resource, types: &Types) -> Result<Type, ApiError> {
    let rules = Rules::new(resource, types)?;
    Ok(match rules.schema() {
        Some(schema) => of_schema(schema, true),
        None => {
            let name = schema::message_name(resource.group, resource.version(), resource.kind);
            schema::name(&name).map_or(Type::Any(UNKNOWN), |name| of_message(name, &mut Vec::new()))
        }
    })
}

fn map(value: Type) -> Type {
    Type::Map(Arc::new(TEXT), Arc::new(value), UNKNOWN)
}

/// `outer` are the messages around this one. Some contain themselves.
fn of_message(message: &'static str, outer: &mut Vec<&'static str>) -> Type {
    if outer.contains(&message) {
        return Type::Any(UNKNOWN);
    }
    outer.push(message);
    let mut fields = BTreeMap::new();
    collect(message, outer, &mut fields);
    outer.pop();
    Type::Object(Arc::new(Object {
        name: message.to_owned(),
        fields,
    }))
}

fn collect(
    message: &'static str,
    outer: &mut Vec<&'static str>,
    fields: &mut BTreeMap<Arc<str>, Field>,
) {
    // The schema only has them where they are not the same for all types.
    if outer.len() == 1 {
        for name in &IDENTITY[..2] {
            put(fields, name, TEXT);
        }
    }
    for field in schema::fields(message).unwrap_or_default() {
        if field.presence == Presence::Inline {
            collect(field.kind, outer, fields);
            continue;
        }
        let one = of_kind(field.kind, outer);
        let kind = match field.container {
            Container::One => one,
            Container::List => Type::list(one, UNKNOWN),
            Container::Map => map(one),
            Container::MapOfLists => map(Type::list(one, UNKNOWN)),
        };
        put(fields, field.name, kind);
    }
}

fn put(fields: &mut BTreeMap<Arc<str>, Field>, name: &str, kind: Type) {
    if let Some(escaped) = escape(name) {
        let name = name.to_owned();
        fields.insert(escaped.into(), Field { name, kind });
    }
}

fn of_kind(kind: &'static str, outer: &mut Vec<&'static str>) -> Type {
    match kind {
        "string" | "duration" => TEXT,
        "int" => Type::Int,
        "bool" => Type::Bool,
        "bytes" => Type::Bytes(UNKNOWN),
        "float" => Type::Double,
        "time" | "microtime" => Type::Timestamp,
        message if schema::fields(message).is_some() => of_message(message, outer),
        // Such as quantities, which are numbers or texts.
        _ => Type::Any(UNKNOWN),
    }
}

fn of_schema(schema: &Schema, is_whole: bool) -> Type {
    if schema.is_int_or_string || schema.preserves_unknown {
        return Type::Any(UNKNOWN);
    }
    let unknown = Type::Any(UNKNOWN);
    match schema.kind {
        Kind::Any => unknown,
        Kind::Boolean => Type::Bool,
        Kind::Integer => Type::Int,
        Kind::Number => Type::Double,
        Kind::String => match schema.limits().format.as_str() {
            "byte" => Type::Bytes(UNKNOWN),
            "duration" => Type::Duration,
            "date" | "date-time" => Type::Timestamp,
            _ => TEXT,
        },
        Kind::Array => {
            let kind = schema.items.as_deref();
            let kind = kind.map_or(unknown, |items| of_schema(items, false));
            let merge = match &schema.merge {
                structural::Merge::Set => Merge::Set,
                structural::Merge::By(keys) => {
                    let keys = keys.iter().filter_map(|key| Some(escape(key)?.into()));
                    Merge::By(keys.collect())
                }
                _ => Merge::Atomic,
            };
            Type::list_of(Item { kind, merge }, UNKNOWN)
        }
        Kind::Object => {
            if let Others::Schema(others) = &schema.others {
                return map(of_schema(others, false));
            }
            let mut fields = BTreeMap::new();
            for (name, property) in &schema.properties {
                put(&mut fields, name, of_schema(property, false));
            }
            if is_whole || schema.is_embedded {
                let [version, kind, metadata] = IDENTITY;
                put(&mut fields, version, TEXT);
                put(&mut fields, kind, TEXT);
                put(&mut fields, metadata, of_message(METADATA, &mut vec![""]));
            }
            let name = "object".to_owned();
            Type::Object(Arc::new(Object { name, fields }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DEPLOYMENTS, RESOURCES};
    use super::*;
    use crate::cel::{Environment, Program};

    #[test]
    fn all_types_have_fields() {
        for resource in RESOURCES {
            let kind = object_type(resource, &Types::default()).expect(resource.kind);
            let Type::Object(object) = &kind else {
                panic!("{} is {kind}", resource.kind);
            };
            for field in IDENTITY {
                assert!(object.fields.contains_key(field), "{}", resource.kind);
            }
        }
    }

    #[test]
    fn expressions_are_checked_with_types() {
        let kind = object_type(&DEPLOYMENTS, &Types::default()).expect("type");
        let environment = Environment {
            variables: vec![("object", kind)],
            objects: &[],
        };
        let check = |source| Program::compile(source, &environment).map(|program| program.kind);
        for (source, expected) in [
            ("object.spec.replicas", "int"),
            ("object.metadata.labels['a']", "string"),
            ("object.metadata.creationTimestamp", "timestamp"),
            ("object.metadata.__namespace__", "string"),
            (
                "object.spec.template.spec.containers.map(c, c.image)",
                "list(string)",
            ),
            (
                "object.spec.template.spec.containers[0].resources.limits",
                "map(string, dyn)",
            ),
        ] {
            assert_eq!(
                check(source).map(|kind| kind.to_string()),
                Ok(expected.to_owned())
            );
        }
        for (source, expected) in [
            (
                "object.spec.replicas > '1'",
                "'_>_' applied to '(int, string)'",
            ),
            (
                "'a' + object.spec.replicas",
                "'_+_' applied to '(string, int)'",
            ),
            ("object.spec.size", "undefined field 'size'"),
        ] {
            let error = check(source).expect_err(source);
            assert!(error.contains(expected), "{error}");
        }
    }
}
