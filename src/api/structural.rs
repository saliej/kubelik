//! Schemas of custom resources: what objects look like, which fields are dropped, and which values
//! are allowed. Upstream calls these schemas structural.

use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::document::{items, text, unknown_fields};
use super::error::Cause;
use super::validations::{self, Rules};
use super::{format, regular};

/// What identifies an object is always there, whatever the schema says.
pub(super) const IDENTITY: [&str; 3] = ["apiVersion", "kind", "metadata"];
/// Texts in error messages are not longer than this.
const MAX_SHOWN: usize = 200;

/// The type of a value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Kind {
    /// Also for a number or a text (`x-kubernetes-int-or-string`).
    #[default]
    Any,
    Object,
    Array,
    String,
    Integer,
    Number,
    Boolean,
}

impl Kind {
    const ALL: [(&'static str, Self); 6] = [
        ("array", Self::Array),
        ("boolean", Self::Boolean),
        ("integer", Self::Integer),
        ("number", Self::Number),
        ("object", Self::Object),
        ("string", Self::String),
    ];

    fn name(self) -> &'static str {
        let mut all = Self::ALL.iter();
        all.find(|(_, kind)| *kind == self)
            .map_or("any", |(name, _)| name)
    }

    fn fits(self, value: &Value) -> bool {
        match self {
            Self::Any => true,
            Self::Object => value.is_object(),
            Self::Array => value.is_array(),
            Self::String => value.is_string(),
            // A number like 1.0 is also an integer.
            Self::Integer => {
                value.is_i64()
                    || value.is_u64()
                    || value.as_f64().is_some_and(|value| value.fract() == 0.0)
            }
            Self::Number => value.is_number(),
            Self::Boolean => value.is_boolean(),
        }
    }
}

/// The values of fields that have no own schema.
#[derive(Debug, Default)]
pub(super) enum Others {
    #[default]
    None,
    Any,
    Schema(Box<Schema>),
}

/// Which parts of a list or an object can have different owners.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum Merge {
    /// The fields of an object, but all of a list.
    #[default]
    Usual,
    Atomic,
    /// Each value of a list.
    Set,
    /// Each object of a list. These fields tell them apart.
    By(Vec<String>),
}

/// What is known about a value.
#[derive(Debug, Default)]
pub(super) struct Schema {
    pub kind: Kind,
    pub is_int_or_string: bool,
    pub is_nullable: bool,
    pub preserves_unknown: bool,
    /// The value is an object of any type, with its own metadata.
    pub is_embedded: bool,
    pub properties: BTreeMap<String, Schema>,
    pub others: Others,
    pub items: Option<Box<Schema>>,
    pub default: Option<Value>,
    pub merge: Merge,
    checks: Option<Box<Checks>>,
    pub rules: Option<Box<Rules>>,
    /// Whether this or something in it has rules.
    pub has_rules: bool,
}

/// What a schema says about the size of values.
pub(super) struct Limits {
    pub format: String,
    pub length: Option<u64>,
    /// The length of the longest possible value, if only some are possible.
    pub option: Option<u64>,
    pub items: Option<u64>,
    pub properties: Option<u64>,
    pub required: Vec<String>,
}

/// Rules for values that do not change the form of the object.
#[derive(Debug, Default)]
struct Checks {
    options: Option<Vec<Value>>,
    format: Option<String>,
    minimum: Option<(f64, bool)>,
    maximum: Option<(f64, bool)>,
    multiple_of: Option<f64>,
    length: [Option<u64>; 2],
    pattern: Option<(String, Regex)>,
    item_count: [Option<u64>; 2],
    property_count: [Option<u64>; 2],
    required: Vec<String>,
    all_of: Vec<Schema>,
    any_of: Vec<Schema>,
    one_of: Vec<Schema>,
    not: Option<Schema>,
}

/// Where a part of a schema is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Root,
    Field,
    Item,
    /// Inside of `allOf` and similar, which can only restrict values.
    Nested,
}

/// Fields that a schema cannot use at all.
const UNSUPPORTED: [&str; 8] = [
    "$ref",
    "$schema",
    "additionalItems",
    "definitions",
    "dependencies",
    "id",
    "patternProperties",
    "uniqueItems",
];
/// Fields that say more than which values are allowed.
const STRUCTURE: [&str; 12] = [
    "additionalProperties",
    "default",
    "description",
    "nullable",
    "title",
    "x-kubernetes-embedded-resource",
    "x-kubernetes-int-or-string",
    "x-kubernetes-list-map-keys",
    "x-kubernetes-list-type",
    "x-kubernetes-map-type",
    "x-kubernetes-preserve-unknown-fields",
    "x-kubernetes-validations",
];

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty(),
        Value::Array(list) => list.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// Read the schema of an object, and collect what is wrong with it.
pub(super) fn parse(source: &Value, path: &str, causes: &mut Vec<Cause>) -> Schema {
    let mut schema = read(source, path, Level::Root, causes);
    let forbidden = |field: &str, detail| Cause::forbidden(format!("{path}.{field}"), detail);
    if schema.kind != Kind::Object {
        let detail = "must be object at the root";
        let field = format!("{path}.type");
        causes.push(Cause::invalid(field, &source["type"], detail));
    }
    if schema.is_nullable {
        causes.push(forbidden("nullable", "nullable cannot be true at the root"));
    }
    if !matches!(schema.others, Others::None) {
        let detail = "must not be used at the root";
        causes.push(forbidden("additionalProperties", detail));
    }
    for name in IDENTITY {
        let Some(property) = schema.properties.get(name) else {
            continue;
        };
        let field = format!("{path}.properties[{name}]");
        if property.default.is_some() {
            let detail = format!("must not be set in top-level {name}");
            causes.push(Cause::forbidden(format!("{field}.default"), &detail));
        }
        let is_plain = name != "metadata"
            || property.items.is_none()
                && matches!(property.others, Others::None)
                && !property.preserves_unknown
                && property
                    .properties
                    .keys()
                    .all(|key| ["name", "generateName"].contains(&key.as_str()));
        if !is_plain {
            let detail = "must not specify anything other than name and generateName, but metadata \
                          is implicitly specified";
            causes.push(Cause::forbidden(field, detail));
        }
    }
    if causes.is_empty() {
        validations::compile(&mut schema, source, path, causes);
        schema.find_rules();
        check_defaults(&schema, path, causes);
    }
    schema
}

/// Defaults have to be valid values themselves.
fn check_defaults(schema: &Schema, path: &str, causes: &mut Vec<Cause>) {
    if let Some(default) = &schema.default {
        let field = format!("{path}.default");
        let mut value = default.clone();
        for unknown in schema.prune(&mut value) {
            let detail = format!("the field {unknown:?} is unknown");
            causes.push(Cause::invalid(&field, default, &detail));
        }
        // Parts of it can have their own defaults.
        schema.set_defaults(&mut value);
        schema.validate(&value, None, &field, causes);
    }
    for (name, property) in &schema.properties {
        check_defaults(property, &format!("{path}.properties[{name}]"), causes);
    }
    if let Others::Schema(others) = &schema.others {
        check_defaults(others, &format!("{path}.additionalProperties"), causes);
    }
    if let Some(items) = &schema.items {
        check_defaults(items, &format!("{path}.items"), causes);
    }
}

fn read(source: &Value, path: &str, level: Level, causes: &mut Vec<Cause>) -> Schema {
    let at = |field: &str| format!("{path}.{field}");
    let is_true = |field: &str| source[field] == true;
    let is_nested = level == Level::Nested;
    for field in UNSUPPORTED {
        if !is_empty(&source[field]) {
            causes.push(Cause::forbidden(at(field), "is not supported"));
        }
    }

    let kind = text(source, &["type"]);
    let mut schema = Schema {
        kind: match Kind::ALL.iter().find(|(name, _)| *name == kind) {
            Some((_, kind)) => *kind,
            None => {
                if !kind.is_empty() {
                    let names = Kind::ALL.map(|(name, _)| name);
                    causes.push(Cause::unsupported(at("type"), kind, &names));
                }
                Kind::Any
            }
        },
        is_int_or_string: is_true("x-kubernetes-int-or-string"),
        is_nullable: is_true("nullable"),
        preserves_unknown: is_true("x-kubernetes-preserve-unknown-fields"),
        is_embedded: is_true("x-kubernetes-embedded-resource"),
        default: source
            .get("default")
            .filter(|value| !value.is_null())
            .cloned(),
        ..Schema::default()
    };
    if is_nested {
        for field in STRUCTURE {
            if !is_empty(&source[field]) {
                causes.push(Cause::forbidden(
                    at(field),
                    "must be empty to be structural",
                ));
            }
        }
        if schema.kind != Kind::Any {
            // Only the usual way to say that a value is a number or a text.
            causes.push(Cause::forbidden(
                at("type"),
                "must be empty to be structural",
            ));
        }
        if !source["properties"]["metadata"].is_null() {
            let field = at("properties[metadata]");
            let detail = "must not be specified in a nested context";
            causes.push(Cause::forbidden(field, detail));
        }
    } else if schema.kind == Kind::Any
        && kind.is_empty()
        && !schema.is_int_or_string
        && !schema.preserves_unknown
    {
        let detail = match level {
            Level::Root => "must not be empty at the root",
            Level::Item => "must not be empty for specified array items",
            _ => "must not be empty for specified object fields",
        };
        causes.push(Cause::required(at("type"), detail));
    }
    if source["x-kubernetes-preserve-unknown-fields"] == false {
        let field = "x-kubernetes-preserve-unknown-fields";
        let detail = "must be true or undefined";
        causes.push(Cause::invalid(at(field), &source[field], detail));
    }
    if schema.is_int_or_string && (schema.preserves_unknown || schema.is_embedded) {
        let field = at("x-kubernetes-int-or-string");
        let detail = "cannot be used together with other extensions";
        causes.push(Cause::forbidden(field, detail));
    }
    if schema.is_embedded {
        let has_content = schema.preserves_unknown || !is_empty(&source["properties"]);
        if schema.kind != Kind::Object {
            let detail = "must be object if x-kubernetes-embedded-resource is true";
            causes.push(Cause::invalid(at("type"), &source["type"], detail));
        } else if !has_content {
            let detail = "must not be empty if x-kubernetes-embedded-resource is true without \
                          x-kubernetes-preserve-unknown-fields";
            causes.push(Cause::required(at("properties"), detail));
        }
    }

    let below = |level| if is_nested { Level::Nested } else { level };
    for (name, property) in source["properties"].as_object().into_iter().flatten() {
        let field = at(&format!("properties[{name}]"));
        // Its content is always the same, so that it does not need a type for anything.
        let property = read(property, &field, below(Level::Field), causes);
        schema.properties.insert(name.clone(), property);
    }
    match &source["additionalProperties"] {
        Value::Null => {}
        Value::Bool(true) => schema.others = Others::Any,
        Value::Bool(false) => {
            let detail = "additionalProperties cannot be set to false";
            causes.push(Cause::forbidden(at("additionalProperties"), detail));
        }
        others => {
            if !schema.properties.is_empty() {
                let detail = "additionalProperties and properties are mutual exclusive";
                causes.push(Cause::forbidden(at("additionalProperties"), detail));
            }
            let others = read(
                others,
                &at("additionalProperties"),
                below(Level::Field),
                causes,
            );
            schema.others = Others::Schema(Box::new(others));
        }
    }
    match &source["items"] {
        Value::Null if schema.kind == Kind::Array && !is_nested => {
            causes.push(Cause::required(at("items"), "must be specified"));
        }
        Value::Null => {}
        Value::Array(_) => {
            let detail = "items must be a schema object and not an array";
            causes.push(Cause::forbidden(at("items"), detail));
        }
        items => {
            let items = read(items, &at("items"), below(Level::Item), causes);
            schema.items = Some(Box::new(items));
        }
    }
    schema.merge = read_merge(source, &schema, path, causes);
    schema.checks = read_checks(source, path, causes).map(Box::new);
    schema
}

fn read_merge(source: &Value, schema: &Schema, path: &str, causes: &mut Vec<Cause>) -> Merge {
    let at = |field: &str| format!("{path}.{field}");
    let (list, map) = ("x-kubernetes-list-type", "x-kubernetes-map-type");
    let keys: Vec<_> = items(&source["x-kubernetes-list-map-keys"])
        .iter()
        .filter_map(|key| key.as_str().map(str::to_owned))
        .collect();
    for (field, kind) in [(list, Kind::Array), (map, Kind::Object)] {
        if !source[field].is_null() && schema.kind != kind {
            let detail = format!("must be {} if {field} is specified", kind.name());
            causes.push(Cause::invalid(at("type"), &source["type"], &detail));
        }
    }
    if !keys.is_empty() && source[list] != "map" {
        let detail = "must be map if x-kubernetes-list-map-keys is non-empty";
        causes.push(Cause::invalid(at(list), &source[list], detail));
    }
    match text(source, &[map]) {
        "" | "granular" => {}
        "atomic" => return Merge::Atomic,
        other => causes.push(Cause::unsupported(at(map), other, &["atomic", "granular"])),
    }
    let item = schema.items.as_deref();
    match text(source, &[list]) {
        "" => Merge::Usual,
        "atomic" => Merge::Atomic,
        "set" => {
            let is_whole = item.is_none_or(|item| match item.kind {
                Kind::Object => item.merge == Merge::Atomic,
                Kind::Array => [Merge::Usual, Merge::Atomic].contains(&item.merge),
                _ => true,
            });
            if !is_whole {
                let detail = "must be atomic as item of a list with x-kubernetes-list-type=set";
                causes.push(Cause::invalid(at("items"), &Value::Null, detail));
            }
            Merge::Set
        }
        "map" => {
            let field = at("x-kubernetes-list-map-keys");
            if keys.is_empty() {
                let detail = "must not be empty if x-kubernetes-list-type is map";
                causes.push(Cause::required(&field, detail));
            }
            if item.is_some_and(|item| item.kind != Kind::Object) {
                let detail = "must be object if parent array's x-kubernetes-list-type is map";
                let kind = &source["items"]["type"];
                causes.push(Cause::invalid(at("items.type"), kind, detail));
            }
            let mut seen = BTreeSet::new();
            for key in &keys {
                let property = item.and_then(|item| item.properties.get(key));
                let keys = &source["x-kubernetes-list-map-keys"];
                let mut refuse = |detail| causes.push(Cause::invalid(&field, keys, detail));
                match property {
                    None => refuse("entries must all be names of item properties"),
                    Some(property) if [Kind::Object, Kind::Array].contains(&property.kind) => {
                        refuse("entries must refer to scalar properties");
                    }
                    Some(property) => {
                        let required = items(&source["items"]["required"]);
                        if property.default.is_none() && !required.iter().any(|name| name == key) {
                            let field = at(&format!("items.properties[{key}].default"));
                            let detail = "this property is in x-kubernetes-list-map-keys, so it \
                                          must have a default or be a required property";
                            causes.push(Cause::required(field, detail));
                        }
                    }
                }
                if !seen.insert(key) {
                    causes.push(Cause::duplicate(&field, key));
                }
            }
            Merge::By(keys)
        }
        other => {
            let options = ["atomic", "set", "map"];
            causes.push(Cause::unsupported(at(list), other, &options));
            Merge::Usual
        }
    }
}

/// Whether schemas say that a value is a number or a text, which is the only way in which they may
/// contain types.
fn is_int_or_string(any_of: &Value) -> bool {
    let types = items(any_of).iter().map(|option| {
        let fields = option.as_object().filter(|fields| fields.len() == 1);
        fields.and_then(|fields| fields.get("type")?.as_str())
    });
    types.collect::<Vec<_>>() == [Some("integer"), Some("string")]
}

/// Read the rules for values. `None` if there are none.
fn read_checks(source: &Value, path: &str, causes: &mut Vec<Cause>) -> Option<Checks> {
    let at = |field: &str| format!("{path}.{field}");
    let count = |field: &str| source[field].as_u64();
    let limit = |field: &str, exclusive: &str| {
        let limit = source[field].as_f64()?;
        Some((limit, source[exclusive] == true))
    };
    let mut checks = Checks {
        options: source["enum"].as_array().cloned(),
        format: Some(text(source, &["format"]).to_owned()).filter(|format| !format.is_empty()),
        minimum: limit("minimum", "exclusiveMinimum"),
        maximum: limit("maximum", "exclusiveMaximum"),
        multiple_of: source["multipleOf"].as_f64().filter(|number| *number > 0.0),
        length: [count("minLength"), count("maxLength")],
        pattern: None,
        item_count: [count("minItems"), count("maxItems")],
        property_count: [count("minProperties"), count("maxProperties")],
        required: items(&source["required"])
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
        ..Checks::default()
    };
    let pattern = text(source, &["pattern"]);
    if !pattern.is_empty() {
        match regular::compile(pattern) {
            Ok(compiled) => checks.pattern = Some((pattern.to_owned(), compiled)),
            Err(error) => {
                let detail = format!("must be a valid regular expression, but isn't: {error}");
                causes.push(Cause::invalid(at("pattern"), &source["pattern"], &detail));
            }
        }
    }
    let allows_types = source["x-kubernetes-int-or-string"] == true;
    let mut list = |field: &str| {
        // The type already says it.
        if field == "anyOf" && allows_types && is_int_or_string(&source[field]) {
            return Vec::new();
        }
        let schemas = items(&source[field]).iter().enumerate();
        let schemas = schemas.filter(|(index, schema)| {
            // The same, together with other rules.
            let is_type = field == "allOf"
                && *index == 0
                && allows_types
                && schema.as_object().is_some_and(|fields| fields.len() == 1)
                && is_int_or_string(&schema["anyOf"]);
            !is_type
        });
        schemas
            .map(|(index, schema)| {
                let path = at(&format!("{field}[{index}]"));
                read(schema, &path, Level::Nested, causes)
            })
            .collect()
    };
    (checks.all_of, checks.any_of, checks.one_of) = (list("allOf"), list("anyOf"), list("oneOf"));
    checks.not = source
        .get("not")
        .filter(|schema| schema.is_object())
        .map(|schema| read(schema, &at("not"), Level::Nested, causes));
    let is_used = checks.options.is_some()
        || checks.format.is_some()
        || checks.minimum.is_some()
        || checks.maximum.is_some()
        || checks.multiple_of.is_some()
        || checks.pattern.is_some()
        || [checks.length, checks.item_count, checks.property_count]
            .iter()
            .flatten()
            .any(Option::is_some)
        || checks.not.is_some()
        || !checks.required.is_empty()
        || ![&checks.all_of, &checks.any_of, &checks.one_of]
            .iter()
            .all(|list| list.is_empty());
    is_used.then_some(checks)
}

pub(super) fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

impl Schema {
    /// Remember where rules are, so that they are not looked for in each object.
    fn find_rules(&mut self) -> bool {
        self.has_rules = self.rules.is_some();
        for property in self.properties.values_mut() {
            self.has_rules |= property.find_rules();
        }
        if let Others::Schema(others) = &mut self.others {
            self.has_rules |= others.find_rules();
        }
        if let Some(items) = &mut self.items {
            self.has_rules |= items.find_rules();
        }
        self.has_rules
    }

    pub(super) fn limits(&self) -> Limits {
        let none = Checks::default();
        let checks = self.checks.as_deref().unwrap_or(&none);
        let options = checks.options.iter().flatten().filter_map(Value::as_str);
        Limits {
            format: checks.format.clone().unwrap_or_default(),
            length: checks.length[1],
            option: options.map(|option| option.len() as u64).max(),
            items: checks.item_count[1],
            properties: checks.property_count[1],
            required: checks.required.clone(),
        }
    }

    /// What tells an item of a list apart from the others. `None` if nothing does.
    pub(super) fn identity(&self, item: &Value) -> Option<String> {
        match &self.merge {
            Merge::Set => Some(item.to_string()),
            Merge::By(keys) => {
                let keys = keys.iter().map(|key| item[key].to_string());
                Some(keys.collect::<Vec<_>>().join(","))
            }
            _ => None,
        }
    }

    /// The items of an old list by their identities. Only items with keys have old values, like in
    /// Kubernetes: an item of a set that is still there does not count as unchanged.
    pub(super) fn correlate<'a>(&self, old: &'a [Value]) -> BTreeMap<String, &'a Value> {
        let has_keys = matches!(self.merge, Merge::By(_));
        let old = old.iter().filter(|_| has_keys);
        old.filter_map(|item| Some((self.identity(item)?, item)))
            .collect()
    }

    /// The schema of a field. The second value is false if the field is unknown.
    pub(super) fn field(&self, name: &str) -> (Option<&Self>, bool) {
        match (self.properties.get(name), &self.others) {
            (Some(schema), _) => (Some(schema), true),
            (None, Others::Schema(schema)) => (Some(schema), true),
            (None, Others::Any) => (None, true),
            (None, Others::None) => (None, self.preserves_unknown),
        }
    }

    /// Remove the unknown fields of an object, and return their paths.
    pub(super) fn prune_object(&self, object: &mut Value) -> Vec<String> {
        let mut removed = Vec::new();
        self.prune_at(object, true, "", &mut removed);
        removed
    }

    fn prune(&self, value: &mut Value) -> Vec<String> {
        let mut removed = Vec::new();
        self.prune_at(value, false, "", &mut removed);
        removed
    }

    fn prune_at(&self, value: &mut Value, is_object: bool, path: &str, removed: &mut Vec<String>) {
        match value {
            Value::Object(fields) => fields.retain(|key, value| {
                if (is_object || self.is_embedded) && IDENTITY.contains(&key.as_str()) {
                    return true;
                }
                let path = join(path, key);
                match self.field(key) {
                    (Some(schema), _) => schema.prune_at(value, false, &path, removed),
                    (None, true) => {}
                    (None, false) => {
                        removed.push(path);
                        return false;
                    }
                }
                true
            }),
            Value::Array(list) => {
                for (index, item) in list.iter_mut().enumerate() {
                    let path = format!("{path}[{index}]");
                    match &self.items {
                        Some(items) => items.prune_at(item, false, &path, removed),
                        // The values are preserved as well.
                        None if self.preserves_unknown => {}
                        None => Self::default().prune_at(item, false, &path, removed),
                    }
                }
            }
            _ => {}
        }
    }

    /// Fill in defaults. A null where none is allowed is the same as a missing field.
    pub(super) fn set_defaults(&self, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|key, value| {
                    let schema = self.field(key).0;
                    !value.is_null()
                        || schema.is_none_or(|schema| {
                            schema.is_nullable || schema.default.is_some() || schema.accepts_all()
                        })
                });
                for (name, schema) in &self.properties {
                    if let Some(default) = &schema.default {
                        let value = fields
                            .entry(name.as_str())
                            .or_insert_with(|| default.clone());
                        if value.is_null() && !schema.is_nullable {
                            *value = default.clone();
                        }
                    }
                }
                for (key, value) in fields.iter_mut() {
                    if let Some(schema) = self.field(key).0 {
                        schema.set_default(value);
                    }
                }
            }
            Value::Array(list) => {
                for item in list {
                    if let Some(schema) = &self.items {
                        schema.set_default(item);
                    }
                }
            }
            _ => {}
        }
    }

    fn set_default(&self, value: &mut Value) {
        if let (Value::Null, false, Some(default)) = (&*value, self.is_nullable, &self.default) {
            *value = default.clone();
        }
        self.set_defaults(value);
    }

    /// Whether nothing is known about the value, so that it can also be null.
    fn accepts_all(&self) -> bool {
        self.kind == Kind::Any && !self.is_int_or_string
    }

    /// Check an object. Parts that did not change since the old version are not checked again, so
    /// that objects stay usable when a schema becomes stricter.
    pub(super) fn validate(
        &self,
        value: &Value,
        old: Option<&Value>,
        path: &str,
        causes: &mut Vec<Cause>,
    ) {
        if old == Some(value) {
            return;
        }
        if value.is_null() {
            if !self.is_nullable && !self.accepts_all() {
                self.refuse_type(value, path, causes);
            }
            return;
        }
        let fits = if self.is_int_or_string {
            value.is_string() || Kind::Integer.fits(value)
        } else {
            self.kind.fits(value)
        };
        if !fits {
            self.refuse_type(value, path, causes);
            return;
        }
        if let Some(checks) = &self.checks {
            checks.validate(self, value, path, causes);
        }
        if self.is_embedded {
            validate_embedded(value, path, causes);
        }
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if let Some(schema) = self.field(key).0 {
                        let old = old.and_then(|old| old.get(key));
                        schema.validate(value, old, &join(path, key), causes);
                    }
                }
            }
            Value::Array(list) => self.validate_list(list, old, path, causes),
            _ => {}
        }
    }

    fn refuse_type(&self, value: &Value, path: &str, causes: &mut Vec<Cause>) {
        let found = match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        let wanted = if self.is_int_or_string {
            "integer,string"
        } else {
            self.kind.name()
        };
        let detail = format!("{path} in body must be of type {wanted}: {found:?}");
        let mut cause = Cause::invalid(path, &found.into(), &detail);
        cause.reason = "FieldValueTypeInvalid";
        causes.push(cause);
    }

    fn validate_list(
        &self,
        list: &[Value],
        old: Option<&Value>,
        path: &str,
        causes: &mut Vec<Cause>,
    ) {
        let old = self.correlate(old.map(items).unwrap_or_default());
        let mut seen = BTreeSet::new();
        for (index, item) in list.iter().enumerate() {
            let path = format!("{path}[{index}]");
            let identity = self.identity(item);
            let old = identity.as_ref().and_then(|identity| old.get(identity));
            if let Some(schema) = &self.items {
                schema.validate(item, old.copied(), &path, causes);
            }
            if let Some(identity) = identity
                && !seen.insert(identity)
            {
                let shown = match &self.merge {
                    Merge::By(keys) => {
                        let keys = keys.iter().map(|key| (key.clone(), item[key].clone()));
                        Value::Object(keys.collect()).to_string()
                    }
                    _ => item.to_string(),
                };
                causes.push(Cause {
                    field: path,
                    reason: "FieldValueDuplicate",
                    message: format!("Duplicate value: {}", shorten(&shown)),
                });
            }
        }
    }
}

/// Objects in objects need a type, and valid metadata.
fn validate_embedded(value: &Value, path: &str, causes: &mut Vec<Cause>) {
    for key in ["apiVersion", "kind"] {
        if text(value, &[key]).is_empty() {
            causes.push(Cause::required(join(path, key), "must not be empty"));
        }
    }
    if let Err(error) = metadata(&value["metadata"]) {
        let path = join(path, "metadata");
        causes.push(Cause::invalid(path, &Value::Null, &error));
    }
}

/// Read metadata. Returns the known part.
pub(super) fn metadata(value: &Value) -> Result<Value, String> {
    if value.is_null() {
        return Ok(Map::new().into());
    }
    let metadata = ObjectMeta::deserialize(value).map_err(|error| error.to_string())?;
    serde_json::to_value(metadata).map_err(|error| error.to_string())
}

/// Remove unknown fields from the metadata of an object, and return their paths.
pub(super) fn prune_metadata(object: &mut Value) -> Result<Vec<String>, String> {
    let known = metadata(&object["metadata"]).map_err(|error| format!("metadata: {error}"))?;
    let unknown = unknown_fields(&object["metadata"], &known);
    if !unknown.is_empty() {
        object["metadata"] = known;
    }
    let paths = unknown.iter().map(|path| format!("metadata.{path}"));
    Ok(paths.collect())
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(MAX_SHOWN) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

impl Checks {
    fn validate(&self, schema: &Schema, value: &Value, path: &str, causes: &mut Vec<Cause>) {
        let mut refuse = |detail: &str| {
            let detail = format!("{path} in body {detail}");
            let shown = match value {
                Value::Object(_) => "object".into(),
                Value::Array(_) => "array".into(),
                Value::String(text) => shorten(text).into(),
                simple => simple.clone(),
            };
            causes.push(Cause::invalid(path, &shown, &detail));
        };
        if let Some(options) = &self.options
            && !options.iter().any(|option| is_same(option, value))
        {
            let options: Vec<_> = options
                .iter()
                .map(|option| option.as_str().map_or(option.to_string(), str::to_owned))
                .collect();
            let shown = value.as_str().map_or(value.to_string(), str::to_owned);
            let options: Vec<_> = options.iter().map(String::as_str).collect();
            causes.push(Cause::unsupported(path, &shorten(&shown), &options));
            return;
        }
        let limits = |[least, most]: [Option<u64>; 2], count: usize| {
            let count = count as u64;
            let least = least.filter(|least| count < *least);
            let most = most.filter(|most| count > *most);
            (least, most)
        };
        match value {
            Value::Number(number) => {
                let number = number.as_f64().unwrap_or_default();
                if let Some((limit, is_exclusive)) = self.minimum
                    && (number < limit || is_exclusive && number <= limit)
                {
                    let or_equal = if is_exclusive { "" } else { " or equal to" };
                    refuse(&format!("should be greater than{or_equal} {limit}"));
                }
                if let Some((limit, is_exclusive)) = self.maximum
                    && (number > limit || is_exclusive && number >= limit)
                {
                    let or_equal = if is_exclusive { "" } else { " or equal to" };
                    refuse(&format!("should be less than{or_equal} {limit}"));
                }
                if let Some(factor) = self.multiple_of {
                    let quotient = number / factor;
                    if (quotient - quotient.round()).abs() > 1e-9 * quotient.abs().max(1.0) {
                        refuse(&format!("should be a multiple of {factor}"));
                    }
                }
                let is_small = value
                    .as_i64()
                    .is_some_and(|number| i32::try_from(number).is_ok());
                if self.format.as_deref() == Some("int32") && !is_small {
                    refuse("should fit in 32 bits");
                }
            }
            Value::String(text) => {
                let (least, most) = limits(self.length, text.chars().count());
                if let Some(least) = least {
                    refuse(&format!("should be at least {least} chars long"));
                }
                if let Some(most) = most {
                    refuse(&format!("should be at most {most} chars long"));
                }
                if let Some((source, pattern)) = &self.pattern
                    && !pattern.is_match(text)
                {
                    refuse(&format!("should match '{source}'"));
                }
                let is_text = [Kind::Any, Kind::String].contains(&schema.kind);
                if let Some(format) = self.format.as_deref().filter(|_| is_text)
                    && !format::is_valid(format, text)
                {
                    refuse(&format!("must be of type {format}: {:?}", shorten(text)));
                }
            }
            Value::Array(list) => {
                let (least, most) = limits(self.item_count, list.len());
                if let Some(least) = least {
                    refuse(&format!("should have at least {least} items"));
                }
                if let Some(most) = most {
                    refuse(&format!("should have at most {most} items"));
                }
            }
            Value::Object(fields) => {
                let (least, most) = limits(self.property_count, fields.len());
                if let Some(least) = least {
                    refuse(&format!("should have at least {least} properties"));
                }
                if let Some(most) = most {
                    refuse(&format!("should have at most {most} properties"));
                }
                for name in &self.required {
                    if !fields.contains_key(name) {
                        causes.push(Cause::required(join(path, name), ""));
                    }
                }
            }
            _ => {}
        }
        self.validate_combinations(value, path, causes);
    }

    fn validate_combinations(&self, value: &Value, path: &str, causes: &mut Vec<Cause>) {
        for schema in &self.all_of {
            schema.validate(value, None, path, causes);
        }
        let fits = |schema: &Schema| {
            let mut causes = Vec::new();
            schema.validate(value, None, path, &mut causes);
            causes.is_empty()
        };
        let mut refuse = |detail: &str| {
            let detail = format!("{path:?} {detail}");
            causes.push(Cause::invalid(path, &Value::Null, &detail));
        };
        if !self.any_of.is_empty() && !self.any_of.iter().any(fits) {
            refuse("must validate at least one schema (anyOf)");
        }
        if !self.one_of.is_empty() {
            let count = self.one_of.iter().filter(|schema| fits(schema)).count();
            if count != 1 {
                let detail = "must validate one and only one schema (oneOf). Found";
                let found = if count == 0 { "none valid" } else { "several" };
                refuse(&format!("{detail} {found}"));
            }
        }
        if self.not.as_ref().is_some_and(fits) {
            refuse("must not validate the schema (not)");
        }
    }
}

/// Compare values. Numbers can be written differently.
fn is_same(one: &Value, other: &Value) -> bool {
    one == other || one.is_number() && other.is_number() && one.as_f64() == other.as_f64()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema(properties: Value) -> Schema {
        let mut causes = Vec::new();
        let source = json!({"type": "object", "properties": properties});
        let schema = parse(&source, "schema", &mut causes);
        assert_eq!(causes, []);
        schema
    }

    fn problems(properties: &Value) -> Vec<String> {
        let mut causes = Vec::new();
        let source = json!({"type": "object", "properties": properties});
        parse(&source, "", &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    fn check(schema: &Schema, value: &Value, old: Option<&Value>) -> Vec<(String, &'static str)> {
        let mut causes = Vec::new();
        schema.validate(value, old, "", &mut causes);
        let causes = causes.into_iter();
        causes.map(|cause| (cause.field, cause.reason)).collect()
    }

    #[test]
    fn unknown_fields_are_removed() {
        let schema = schema(json!({
            "spec": {"type": "object", "properties": {
                "size": {"type": "integer"},
                "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                "any": {"type": "object", "x-kubernetes-preserve-unknown-fields": true,
                    "properties": {"known": {"type": "object"}}},
                "list": {"type": "array", "items": {"type": "object", "properties": {
                    "a": {"type": "string"}}}},
                "template": {"type": "object", "x-kubernetes-embedded-resource": true,
                    "properties": {"spec": {"type": "object"}}},
            }},
        }));
        let mut object = json!({
            "apiVersion": "a/v1", "kind": "A", "metadata": {"name": "a"}, "extra": 1,
            "spec": {
                "size": 1, "seize": 2, "labels": {"x": "y"},
                "any": {"x": {"y": 1}, "known": {"z": 1}},
                "list": [{"a": "1"}, {"b": 1}],
                "template": {"kind": "B", "metadata": {"labels": {}}, "spec": {}, "status": {}},
            },
        });
        assert_eq!(
            schema.prune_object(&mut object),
            [
                "extra",
                "spec.any.known.z",
                "spec.list[1].b",
                "spec.seize",
                "spec.template.status"
            ]
        );
        assert_eq!(object["spec"]["any"], json!({"x": {"y": 1}, "known": {}}));
        assert_eq!(object["metadata"]["name"], "a");
    }

    #[test]
    fn defaults_fill_missing_fields() {
        let schema = schema(json!({
            "spec": {"type": "object", "default": {}, "properties": {
                "size": {"type": "integer", "default": 1},
                "maybe": {"type": "string", "nullable": true, "default": "x"},
                "plain": {"type": "string"},
                "list": {"type": "array", "items": {"type": "object", "properties": {
                    "port": {"type": "integer", "default": 80}}}},
            }},
        }));
        for (spec, expected) in [
            (json!(null), json!({"size": 1, "maybe": "x"})),
            (
                json!({"size": null, "maybe": null, "plain": null}),
                json!({"size": 1, "maybe": null}),
            ),
            (
                json!({"size": 2, "maybe": "", "list": [{}, {"port": 1}]}),
                json!({"size": 2, "maybe": "", "list": [{"port": 80}, {"port": 1}]}),
            ),
        ] {
            let mut object = json!({"spec": spec});
            schema.set_defaults(&mut object);
            assert_eq!(object["spec"], expected);
        }
    }

    #[test]
    fn values_are_checked() {
        let schema = schema(json!({
            "a": {"type": "integer", "minimum": 1, "maximum": 5, "exclusiveMaximum": true},
            "b": {"type": "string", "pattern": "^\\d+$", "maxLength": 3},
            "c": {"type": "string", "enum": ["x", "y"]},
            "d": {"x-kubernetes-int-or-string": true,
                "anyOf": [{"type": "integer"}, {"type": "string"}]},
            "e": {"type": "object", "required": ["f"], "properties": {"f": {"type": "string"}},
                "oneOf": [{"required": ["g"]}, {"required": ["f"]}]},
            "h": {"type": "array", "x-kubernetes-list-type": "set", "items": {"type": "string"}},
            "i": {"type": "string", "not": {"enum": ["never"]}},
            "j": {"type": "number", "multipleOf": 0.1},
        }));
        for (value, expected) in [
            (
                json!({"a": 1, "b": "12", "c": "x", "d": 1, "e": {"f": ""}, "j": 0.3}),
                vec![],
            ),
            (json!({"a": 5}), vec![("a", "FieldValueInvalid")]),
            (json!({"a": "5"}), vec![("a", "FieldValueTypeInvalid")]),
            (json!({"a": 1.0}), vec![]),
            (json!({"a": 1.5}), vec![("a", "FieldValueTypeInvalid")]),
            (json!({"a": null}), vec![("a", "FieldValueTypeInvalid")]),
            (json!({"b": "12a"}), vec![("b", "FieldValueInvalid")]),
            (json!({"b": "1234"}), vec![("b", "FieldValueInvalid")]),
            (json!({"c": "z"}), vec![("c", "FieldValueNotSupported")]),
            (json!({"d": "80%"}), vec![]),
            (json!({"d": true}), vec![("d", "FieldValueTypeInvalid")]),
            (
                json!({"e": {}}),
                vec![("e.f", "FieldValueRequired"), ("e", "FieldValueInvalid")],
            ),
            (
                json!({"h": ["a", "b", "a"]}),
                vec![("h[2]", "FieldValueDuplicate")],
            ),
            (json!({"i": "never"}), vec![("i", "FieldValueInvalid")]),
            (json!({"j": 0.25}), vec![("j", "FieldValueInvalid")]),
        ] {
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(field, reason)| (field.to_owned(), reason))
                .collect();
            assert_eq!(check(&schema, &value, None), expected, "{value}");
        }
    }

    #[test]
    fn old_values_stay_valid() {
        let schema = schema(json!({
            "name": {"type": "string", "maxLength": 1},
            "size": {"type": "integer"},
            "list": {"type": "array", "x-kubernetes-list-type": "map",
                "x-kubernetes-list-map-keys": ["id"],
                "items": {"type": "object", "required": ["id"], "properties": {
                    "id": {"type": "string"}, "text": {"type": "string", "maxLength": 1}}}},
        }));
        let old = json!({"name": "long", "list": [{"id": "a", "text": "long"}]});
        let new = json!({"name": "long", "size": 1, "list": [
            {"id": "b", "text": "long"}, {"id": "a", "text": "long"}]});
        let expected = [("list[0].text".to_owned(), "FieldValueInvalid")];
        assert_eq!(check(&schema, &new, Some(&old)), expected);
    }

    #[test]
    fn schemas_must_be_structural() {
        for (properties, expected) in [
            (json!({"a": {}}), vec![".properties[a].type"]),
            (json!({"a": {"type": "text"}}), vec![".properties[a].type"]),
            (
                json!({"a": {"type": "array"}}),
                vec![".properties[a].items"],
            ),
            (
                json!({"a": {"type": "string", "pattern": "("}}),
                vec![".properties[a].pattern"],
            ),
            (
                json!({"a": {"type": "string", "anyOf": [{"type": "string"}]}}),
                vec![".properties[a].anyOf[0].type"],
            ),
            (
                json!({"a": {"type": "integer", "default": "x"}}),
                vec![".properties[a].default"],
            ),
            (
                json!({"a": {"type": "object", "default": {"b": 1}}}),
                vec![".properties[a].default"],
            ),
            (
                json!({"metadata": {"type": "object", "properties": {
                    "labels": {"type": "object"}}}}),
                vec![".properties[metadata]"],
            ),
            (
                json!({"a": {"type": "array", "x-kubernetes-list-type": "map",
                    "items": {"type": "object"}}}),
                vec![".properties[a].x-kubernetes-list-map-keys"],
            ),
            (
                json!({"a": {"type": "object", "$ref": "#/b", "additionalProperties": false}}),
                vec![".properties[a].$ref", ".properties[a].additionalProperties"],
            ),
        ] {
            assert_eq!(problems(&properties), expected, "{properties}");
        }
        // The usual metadata of generated definitions.
        assert!(problems(&json!({"metadata": {"type": "object"}})).is_empty());
    }
}
