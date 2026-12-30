//! Which fields somebody set, and how to merge objects by field. The rules are those of
//! `structured-merge-diff`, which upstream uses for server-side apply.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Map, Value, json};

use super::schema::{self, Container, Field, Merge};
use super::structural::{self, IDENTITY, Kind, Others, Schema};

/// A set of fields in the form of `fieldsV1`.
///
/// The keys are `f:NAME` for fields, `k:{...}` for messages in lists, and `v:VALUE` for values in
/// lists. Children are never empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Fields {
    /// The field itself belongs to the set, and not only something in it.
    owned: bool,
    children: BTreeMap<String, Fields>,
}

impl Fields {
    pub(super) fn is_empty(&self) -> bool {
        !self.owned && self.children.is_empty()
    }

    fn owned() -> Self {
        Self {
            owned: true,
            children: BTreeMap::new(),
        }
    }

    fn put(&mut self, key: &str, child: Self) {
        if !child.is_empty() {
            self.children.insert(key.to_owned(), child);
        }
    }

    /// Add a field. The object itself has no owner.
    fn insert(&mut self, path: &[String]) {
        let mut current = self;
        for key in path {
            current = current.children.entry(key.clone()).or_default();
        }
        current.owned = !path.is_empty();
    }

    /// Keep some of the own fields, depending on whether they are in both sets.
    fn keep(&self, other: &Self, keep: fn(bool, bool) -> bool) -> Self {
        let none = Self::default();
        let mut result = Self {
            owned: keep(self.owned, other.owned),
            children: BTreeMap::new(),
        };
        for (key, mine) in &self.children {
            let theirs = other.children.get(key).unwrap_or(&none);
            result.put(key, mine.keep(theirs, keep));
        }
        result
    }

    pub(super) fn union(&self, other: &Self) -> Self {
        let mut result = self.clone();
        result.add(other);
        result
    }

    /// Add the fields of another set. The effort only depends on the size of the other one.
    pub(super) fn add(&mut self, other: &Self) {
        self.owned |= other.owned;
        for (key, child) in &other.children {
            match self.children.get_mut(key) {
                Some(own) => own.add(child),
                None => self.put(key, child.clone()),
            }
        }
    }

    pub(super) fn intersection(&self, other: &Self) -> Self {
        self.keep(other, |mine, theirs| mine && theirs)
    }

    /// Remove the fields of the other set, but not what is in them.
    pub(super) fn minus(&self, other: &Self) -> Self {
        self.keep(other, |mine, theirs| mine && !theirs)
    }

    /// Take out a field at the top with everything in it.
    pub(super) fn take(&mut self, name: &str) -> Self {
        self.children
            .remove(&format!("f:{name}"))
            .unwrap_or_default()
    }

    /// Keep only some fields of the items of a list.
    pub(super) fn only_in_items(&self, names: &[&str]) -> Self {
        let mut result = Self::default();
        for (key, item) in &self.children {
            let mut kept = Self::default();
            for name in names {
                let name = format!("f:{name}");
                if let Some(child) = item.children.get(&name) {
                    kept.put(&name, child.clone());
                }
            }
            result.put(key, kept);
        }
        result
    }

    /// Put something back that was taken out.
    pub(super) fn restore(&mut self, name: &str, fields: Self) {
        self.put(&format!("f:{name}"), fields);
    }

    /// Fields by name.
    pub(super) fn of(paths: &[&[&str]]) -> Self {
        let mut result = Self::default();
        for path in paths {
            let path: Vec<_> = path.iter().map(|name| format!("f:{name}")).collect();
            result.insert(&path);
        }
        result
    }

    /// All fields in the form in which upstream shows them to users.
    pub(super) fn paths(&self) -> Vec<String> {
        let mut result = Vec::new();
        self.collect_paths("", &mut result);
        result
    }

    fn collect_paths(&self, prefix: &str, result: &mut Vec<String>) {
        if self.owned {
            result.push(prefix.to_owned());
        }
        for (key, child) in &self.children {
            let (kind, rest) = key.split_at_checked(2).unwrap_or(("", key));
            let step = match kind {
                "f:" => format!(".{rest}"),
                "v:" => format!("[={rest}]"),
                "k:" => {
                    let fields: Map<String, Value> = serde_json::from_str(rest).unwrap_or_default();
                    let fields = fields.iter().map(|(name, value)| format!("{name}={value}"));
                    format!("[{}]", fields.collect::<Vec<_>>().join(","))
                }
                _ => format!("[{rest}]"),
            };
            child.collect_paths(&format!("{prefix}{step}"), result);
        }
    }

    pub(super) fn to_json(&self) -> Value {
        let children = self.children.iter();
        let mut result: Map<_, _> = children
            .map(|(key, child)| (key.clone(), child.to_json()))
            .collect();
        if self.owned && !result.is_empty() {
            result.insert(".".to_owned(), json!({}));
        }
        result.into()
    }

    pub(super) fn from_json(value: &Value) -> Result<Self, String> {
        let mut result = Self::read(value)?;
        result.owned = false;
        Ok(result)
    }

    fn read(value: &Value) -> Result<Self, String> {
        let mut result = Self::default();
        let content = match value {
            Value::Null => return Ok(Self::owned()),
            Value::Object(content) => content,
            _ => return Err("an object is missing".to_owned()),
        };
        for (key, child) in content {
            if key == "." {
                result.owned = true;
                continue;
            }
            let (kind, rest) = key
                .split_at_checked(2)
                .filter(|(kind, _)| kind.ends_with(':'))
                .ok_or_else(|| format!("the key {key:?} has no type"))?;
            let is_wrong = |_| format!("the key {key:?} is invalid");
            let key = match kind {
                "f:" | "i:" => key.clone(),
                // The same key can be written in several ways.
                "k:" => {
                    let fields: Map<String, Value> =
                        serde_json::from_str(rest).map_err(is_wrong)?;
                    format!("k:{}", Value::Object(fields))
                }
                "v:" => {
                    let value: Value = serde_json::from_str(rest).map_err(is_wrong)?;
                    format!("v:{value}")
                }
                // Perhaps a later version knows them.
                _ => continue,
            };
            let child = Self::read(child)?;
            let child = match result.children.get(&key) {
                Some(other) => child.union(other),
                None => child,
            };
            result.put(&key, child);
        }
        // Nothing follows, so that the field itself is meant.
        result.owned |= result.children.is_empty();
        Ok(result)
    }
}

/// How a value consists of parts that can have different owners.
#[derive(Clone, Copy)]
pub(super) enum Shape<'a> {
    /// Has one owner.
    Leaf,
    /// The fields of a message.
    Object(&'static str),
    /// A map with values of this type.
    Map(&'static str),
    /// A list of different values.
    Set,
    /// A list of messages, and the fields that tell them apart.
    List(
        &'static str,
        &'static [(&'static str, Option<&'static str>)],
    ),
    /// A value with a schema that users define. The second value is true for whole objects, which
    /// have metadata.
    Custom(&'a Schema, bool),
    /// A list of such values, and the fields that tell them apart.
    CustomList(&'a Schema, &'a [String]),
    /// A value without a schema. Only objects have parts.
    Unknown,
}

impl<'a> Shape<'a> {
    fn of_schema(schema: &'a Schema) -> Self {
        match (schema.kind, &schema.merge) {
            (Kind::Object, structural::Merge::Usual) => Self::Custom(schema, false),
            (Kind::Array, structural::Merge::Set) => Self::Set,
            (Kind::Array, structural::Merge::By(keys)) => match &schema.items {
                Some(items) => Self::CustomList(items, keys),
                None => Self::Leaf,
            },
            (Kind::Any, _) if schema.preserves_unknown => Self::Unknown,
            _ => Self::Leaf,
        }
    }

    /// The shape of a field in a value with a schema.
    fn of_custom_field(schema: &'a Schema, is_whole: bool, key: &str) -> (Self, bool) {
        if (is_whole || schema.is_embedded) && IDENTITY.contains(&key) {
            let metadata = Self::Object("meta.ObjectMeta");
            return (
                if key == "metadata" {
                    metadata
                } else {
                    Self::Leaf
                },
                true,
            );
        }
        match (schema.properties.get(key), &schema.others) {
            (Some(property), _) => (Self::of_schema(property), true),
            (None, Others::Schema(others)) => (Self::of_schema(others), false),
            _ => (Self::Unknown, false),
        }
    }

    /// The shape of an object.
    pub(super) fn root(message: &str) -> Option<Self> {
        schema::name(message).map(Self::Object)
    }

    fn of_type(kind: &'static str) -> Self {
        if schema::fields(kind).is_some() {
            Self::Object(kind)
        } else {
            Self::Leaf
        }
    }

    fn of_field(field: &'static Field) -> Self {
        match (field.container, &field.merge) {
            (_, Merge::Atomic) | (Container::MapOfLists, _) => Self::Leaf,
            (Container::One, _) => Self::of_type(field.kind),
            (Container::Map, _) => Self::Map(field.kind),
            (Container::List, Merge::Set) => Self::Set,
            (Container::List, Merge::By(keys)) => Self::List(field.kind, keys),
            (Container::List, Merge::Usual) => Self::Leaf,
        }
    }

    /// The shape of a part, and whether the type has a field with this name.
    fn part(self, key: &str) -> (Self, bool) {
        match self {
            Self::Object(message) => match schema::find(message, key) {
                Some(field) => (Self::of_field(field), true),
                None => (Self::Leaf, false),
            },
            Self::Map(kind) => (Self::of_type(kind), false),
            Self::List(message, _) => (Self::Object(message), false),
            Self::Custom(schema, is_whole) => Self::of_custom_field(schema, is_whole, key),
            Self::CustomList(schema, _) => (Self::of_schema(schema), false),
            Self::Unknown => (Self::Unknown, false),
            Self::Leaf | Self::Set => (Self::Leaf, false),
        }
    }

    /// Split two versions of a value into their parts. A null has no parts.
    fn split<'b>(self, values: [Option<&'b Value>; 2]) -> Result<Parts<'b>, String> {
        let is_empty = values.iter().flatten().all(|value| match value {
            Value::Null => true,
            Value::Object(content) => content.is_empty(),
            Value::Array(content) => content.is_empty(),
            _ => false,
        });
        // This way it matters whether something is empty or missing.
        if is_empty {
            return Ok(Parts::None);
        }
        match self {
            Self::Leaf => Ok(Parts::None),
            Self::Object(_) | Self::Map(_) | Self::Custom(..) | Self::Unknown => {
                let maps = values.map(|value| match value {
                    None | Some(Value::Null) => Some(None),
                    Some(Value::Object(content)) => Some(Some(content)),
                    Some(_) => None,
                });
                Ok(match maps {
                    [Some(old), Some(new)] => Parts::Fields([old, new]),
                    _ => Parts::None,
                })
            }
            Self::Set | Self::List(..) | Self::CustomList(..) => {
                let mut lists = [Vec::new(), Vec::new()];
                for (list, value) in lists.iter_mut().zip(values) {
                    match value {
                        None | Some(Value::Null) => {}
                        Some(Value::Array(content)) => {
                            for item in content {
                                list.push((self.key(item)?, item));
                            }
                        }
                        Some(_) => return Ok(Parts::None),
                    }
                }
                Ok(Parts::Items(lists))
            }
        }
    }

    /// What tells an item of a list apart from others.
    fn key(self, item: &Value) -> Result<String, String> {
        let keys: Vec<(&str, Value)> = match self {
            Self::List(_, keys) => {
                let keys = keys.iter();
                keys.map(|(key, default)| (*key, default.map_or(Value::Null, Value::from)))
                    .collect()
            }
            Self::CustomList(schema, keys) => {
                let default = |key: &String| schema.properties.get(key)?.default.clone();
                let keys = keys.iter();
                keys.map(|key| (key.as_str(), default(key).unwrap_or_default()))
                    .collect()
            }
            _ => {
                return match item {
                    Value::Null | Value::Array(_) | Value::Object(_) => {
                        Err(format!("{item} cannot be in a list of simple values"))
                    }
                    simple => Ok(format!("v:{simple}")),
                };
            }
        };
        let mut result = Map::new();
        for (key, default) in &keys {
            let value = match &item[*key] {
                Value::Null => default,
                value => value,
            };
            if !value.is_null() {
                result.insert((*key).to_owned(), value.clone());
            }
        }
        if result.is_empty() {
            let keys: Vec<_> = keys.iter().map(|(key, _)| *key).collect();
            return Err(format!("an item of a list needs {}", keys.join(" or ")));
        }
        Ok(format!("k:{}", Value::Object(result)))
    }
}

/// The parts of two versions of a value.
enum Parts<'a> {
    /// The value can only be seen as a whole.
    None,
    Fields([Option<&'a Map<String, Value>>; 2]),
    Items([Vec<(String, &'a Value)>; 2]),
}

/// The items of a list by key.
fn group<'a>(items: &[(String, &'a Value)]) -> HashMap<String, Vec<&'a Value>> {
    let mut result = HashMap::<_, Vec<_>>::new();
    for (key, item) in items {
        result.entry(key.clone()).or_default().push(*item);
    }
    result
}

/// All fields that an object has.
pub(super) fn collect(shape: Shape, value: &Value) -> Result<Fields, String> {
    if !matches!(shape, Shape::Leaf) && matches!(value, Value::Null) {
        return Ok(Fields::default());
    }
    let mut result = Fields::default();
    match shape.split([None, Some(value)])? {
        // The one who refers to it decides whether something empty counts.
        Parts::None if !matches!(shape, Shape::Leaf) && is_container(value) => {}
        Parts::None => result.owned = true,
        Parts::Fields([_, content]) => {
            for (key, value) in content.into_iter().flatten() {
                let (shape, is_declared) = shape.part(key);
                let mut child = collect(shape, value)?;
                let is_empty = value.is_null() || value.as_object().is_some_and(Map::is_empty);
                child.owned |= is_empty || !is_declared;
                result.put(&format!("f:{key}"), child);
            }
        }
        Parts::Items([_, items]) => {
            for (key, values) in group(&items) {
                let mut child = match values.as_slice() {
                    [value] => collect(shape.part("").0, value)?,
                    _ => Fields::default(),
                };
                child.owned = true;
                result.put(&key, child);
            }
        }
    }
    Ok(result)
}

fn is_container(value: &Value) -> bool {
    value.is_object() || value.is_array()
}

/// The differences between two versions of an object.
#[derive(Debug, Default)]
pub(super) struct Comparison {
    pub added: Fields,
    pub modified: Fields,
    pub removed: Fields,
}

pub(super) fn compare(shape: Shape, old: &Value, new: &Value) -> Result<Comparison, String> {
    let mut result = Comparison::default();
    compare_at(shape, [Some(old), Some(new)], &mut Vec::new(), &mut result)?;
    Ok(result)
}

fn compare_at(
    shape: Shape,
    values: [Option<&Value>; 2],
    path: &mut Vec<String>,
    result: &mut Comparison,
) -> Result<(), String> {
    let [old, new] = values;
    if old == new {
        return Ok(());
    }
    match shape.split(values)? {
        Parts::None => {
            match (old, new) {
                (None, _) => result.added.insert(path),
                (_, None) => result.removed.insert(path),
                _ => result.modified.insert(path),
            }
            return Ok(());
        }
        Parts::Fields(maps) => {
            let keys: BTreeSet<_> = maps.iter().flatten().flat_map(|map| map.keys()).collect();
            for key in keys {
                path.push(format!("f:{key}"));
                let parts = maps.map(|map| map.and_then(|map| map.get(key)));
                compare_at(shape.part(key).0, parts, path, result)?;
                path.pop();
            }
        }
        Parts::Items(lists) => {
            let groups = lists.each_ref().map(|list| group(list));
            let keys: BTreeSet<_> = groups.iter().flat_map(HashMap::keys).collect();
            let shape = shape.part("").0;
            for key in keys {
                let [old, new] = groups
                    .each_ref()
                    .map(|group| group.get(key).map_or(&[][..], Vec::as_slice));
                path.push(key.clone());
                // Items with the same key only count as a whole.
                let (is_old_unique, is_new_unique) = (old.len() < 2, new.len() < 2);
                if is_old_unique && is_new_unique {
                    let parts = [old.first().copied(), new.first().copied()];
                    compare_at(shape, parts, path, result)?;
                } else if !is_old_unique && !is_new_unique {
                    if old != new {
                        result.modified.insert(path);
                    }
                } else if is_new_unique {
                    if let Some(new) = new.first() {
                        compare_at(shape, [None, Some(new)], path, result)?;
                    }
                    result.removed.insert(path);
                } else {
                    if let Some(old) = old.first() {
                        compare_at(shape, [Some(old), None], path, result)?;
                    }
                    result.added.insert(path);
                }
                path.pop();
            }
        }
    }
    if old.is_none() {
        result.added.insert(path);
    } else if new.is_none() {
        result.removed.insert(path);
    }
    Ok(())
}

/// Put the fields of a configuration into an object. A null removes a field.
pub(super) fn merge(shape: Shape, live: &Value, config: &Value) -> Result<Value, String> {
    Ok(merge_at(shape, Some(live), Some(config))?.unwrap_or(Value::Null))
}

fn merge_at(
    shape: Shape,
    live: Option<&Value>,
    config: Option<&Value>,
) -> Result<Option<Value>, String> {
    let Some(config) = config else {
        return Ok(live.cloned());
    };
    Ok(Some(match shape.split([live, Some(config)])? {
        Parts::None if config.is_null() => return Ok(None),
        Parts::None => config.clone(),
        Parts::Fields(maps) => {
            let keys: BTreeSet<_> = maps.iter().flatten().flat_map(|map| map.keys()).collect();
            let mut result = Map::new();
            for key in keys {
                let [live, config] = maps.map(|map| map.and_then(|map| map.get(key)));
                if let Some(value) = merge_at(shape.part(key).0, live, config)? {
                    result.insert(key.clone(), value);
                }
            }
            result.into()
        }
        Parts::Items([live, config]) => merge_lists(shape.part("").0, &live, &config)?.into(),
    }))
}

/// The lists, maps, and objects in a configuration that have one owner, so that they would replace
/// the whole value.
pub(super) fn find_atomic(shape: Shape, config: &Value) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    find_atomic_at(shape, config, "", &mut result)?;
    Ok(result)
}

fn find_atomic_at(
    shape: Shape,
    value: &Value,
    path: &str,
    result: &mut Vec<String>,
) -> Result<(), String> {
    match (shape, value) {
        (Shape::Leaf, Value::Array(_) | Value::Object(_)) | (Shape::Unknown, Value::Array(_)) => {
            result.push(path.to_owned());
        }
        (_, Value::Object(content)) => {
            for (key, value) in content {
                let (part, is_declared) = shape.part(key);
                let path = format!("{path}.{key}");
                if matches!(shape, Shape::Object(_)) && !is_declared {
                    return Err(format!("{path}: field not declared in schema"));
                }
                find_atomic_at(part, value, &path, result)?;
            }
        }
        (Shape::List(..) | Shape::CustomList(..), Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                find_atomic_at(shape.part("").0, item, &format!("{path}[{index}]"), result)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The items of the configuration keep their order, and others stay where they were relative to
/// them.
fn merge_lists(
    shape: Shape,
    live: &[(String, &Value)],
    config: &[(String, &Value)],
) -> Result<Vec<Value>, String> {
    let (live_groups, config_groups) = (group(live), group(config));
    if let Some((key, _)) = config_groups.iter().find(|(_, items)| items.len() > 1) {
        return Err(format!("duplicate entries for key {}", &key[2..]));
    }
    // Items with the same key are replaced instead of merged.
    let live_item = |key: &str| match live_groups.get(key).map(Vec::as_slice) {
        Some([single]) => Some(*single),
        _ => None,
    };
    let mut shared = config
        .iter()
        .map(|(key, _)| key)
        .filter(|key| live_groups.contains_key(*key))
        .peekable();
    let mut result = Vec::with_capacity(live.len().max(config.len()));
    let mut done = BTreeSet::new();
    let (mut live, mut config) = (live.iter().peekable(), config.iter().peekable());
    loop {
        if let Some((key, item)) = live.peek() {
            if !config_groups.contains_key(key) {
                result.push((*item).clone());
                live.next();
                continue;
            }
            // Merged already, or later when the configuration gets there.
            if done.contains(key) || shared.peek().is_some_and(|next| *next != key) {
                live.next();
                continue;
            }
        }
        let Some((key, item)) = config.next() else {
            if live.peek().is_none() {
                return Ok(result);
            }
            live.next();
            continue;
        };
        result.extend(merge_at(shape, live_item(key), Some(item))?);
        done.insert(key);
        if shared.peek().is_some_and(|next| *next == key) {
            shared.next();
        }
    }
}

/// Remove fields from an object.
pub(super) fn remove(shape: Shape, value: &Value, fields: &Fields) -> Value {
    remove_at(shape, value, fields).unwrap_or(Value::Null)
}

/// `None` if nothing remains.
fn remove_at(shape: Shape, value: &Value, fields: &Fields) -> Option<Value> {
    let part = |shape, key: &str, value: &Value| match fields.children.get(key) {
        Some(fields) if fields.owned => None,
        Some(fields) => remove_at(shape, value, fields),
        None => Some(value.clone()),
    };
    match shape.split([None, Some(value)]) {
        Err(_) | Ok(Parts::None) => Some(value.clone()),
        Ok(Parts::Fields([_, content])) => {
            let content = content.into_iter().flatten();
            let remaining: Map<_, _> = content
                .filter_map(|(key, value)| {
                    let value = part(shape.part(key).0, &format!("f:{key}"), value)?;
                    Some((key.clone(), value))
                })
                .collect();
            (!remaining.is_empty()).then(|| remaining.into())
        }
        Ok(Parts::Items([_, items])) => {
            let shape = shape.part("").0;
            let remaining: Vec<_> = items
                .iter()
                .filter_map(|(key, value)| part(shape, key, value))
                .collect();
            (!remaining.is_empty()).then(|| remaining.into())
        }
    }
}

/// Add the fields of messages whose content belongs to the set. They only exist because of it,
/// while users also create entries of maps and lists for their own sake.
pub(super) fn with_parents(shape: Shape, fields: &Fields) -> Fields {
    let mut result = fields.clone();
    for (key, child) in &mut result.children {
        let name = key.strip_prefix("f:");
        let (shape, is_declared) = shape.part(name.unwrap_or_default());
        *child = with_parents(shape, child);
        child.owned |= name.is_some() && is_declared;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape() -> Shape<'static> {
        Shape::root("core.Pod").expect("schema")
    }

    fn pod(containers: &Value) -> Value {
        json!({"spec": {"containers": containers}})
    }

    fn named(names: &[&str]) -> Value {
        names.iter().map(|name| json!({"name": name})).collect()
    }

    #[test]
    fn lists_keep_the_order_of_the_configuration() {
        for (live, config, expected) in [
            ("a b", "b a", "b a"),
            ("a b c", "c a", "b c a"),
            ("x a b", "a n b", "x a n b"),
            ("a x b", "b a", "x b a"),
            ("a b", "c", "a b c"),
            ("", "a b", "a b"),
            ("a x", "a", "a x"),
        ] {
            let [live, config, expected] = [live, config, expected]
                .map(|names| pod(&named(&names.split_whitespace().collect::<Vec<_>>())));
            let merged = merge(shape(), &live, &config).expect("merge");
            assert_eq!(merged, expected, "{live} {config}");
        }
    }

    #[test]
    fn nulls_remove_simple_fields() {
        let live = json!({"metadata": {"labels": {"a": "1"}}, "spec": {"nodeName": "a"}});
        let config = json!({"metadata": {"labels": null}, "spec": {"nodeName": null}});
        let merged = merge(shape(), &live, &config).expect("merge");
        assert_eq!(
            merged,
            json!({"metadata": {"labels": {"a": "1"}}, "spec": {}})
        );
    }

    #[test]
    fn atomic_fields_are_replaced() {
        let live = json!({"spec": {"nodeSelector": {"a": "1"}, "tolerations": [{"key": "a"}]}});
        let config = json!({"spec": {"nodeSelector": {"b": "1"}, "tolerations": [{"key": "b"}]}});
        assert_eq!(merge(shape(), &live, &config).expect("merge"), config);
        let fields = collect(shape(), &config).expect("fields");
        let expected = json!({"f:spec": {"f:nodeSelector": {}, "f:tolerations": {}}});
        assert_eq!(fields.to_json(), expected);
        assert_eq!(fields.paths(), [".spec.nodeSelector", ".spec.tolerations"]);
    }

    #[test]
    fn differences_belong_to_the_smallest_field() {
        let old = pod(&json!([{"name": "a", "image": "1"}, {"name": "b"}]));
        let new = pod(&json!([{"name": "a", "image": "2", "tty": true}]));
        let changes = compare(shape(), &old, &new).expect("compare");
        let name = |name: &str| format!(".spec.containers[name=\"{name}\"]");
        assert_eq!(changes.modified.paths(), [name("a") + ".image"]);
        assert_eq!(changes.added.paths(), [name("a") + ".tty"]);
        assert_eq!(changes.removed.paths(), [name("b"), name("b") + ".name"]);
    }

    #[test]
    fn repeated_items_count_as_a_whole() {
        let env = |values: &[&str]| {
            let values = values.iter();
            let env: Value = values
                .map(|value| json!({"name": "x", "value": value}))
                .collect();
            pod(&json!([{"name": "a", "env": env}]))
        };
        let (one, two, other) = (env(&["1"]), env(&["1", "2"]), env(&["1", "3"]));
        let item = ".spec.containers[name=\"a\"].env[name=\"x\"]".to_owned();
        let changes = |old, new| compare(shape(), old, new).expect("compare");
        assert_eq!(
            changes(&two, &other).modified.paths(),
            std::slice::from_ref(&item)
        );
        assert_eq!(
            changes(&one, &two).added.paths(),
            std::slice::from_ref(&item)
        );
        assert_eq!(changes(&two, &one).removed.paths(), [item]);
        assert!(merge(shape(), &one, &two).is_err());
        assert_eq!(merge(shape(), &two, &one).expect("merge"), one);
    }

    #[test]
    fn sets_survive_their_json_form() {
        let fields = json!({
            "f:metadata": {"f:finalizers": {".": {}, "v:\"a\"": {}}},
            "f:spec": {"f:containers": {"k:{\"name\":\"a\"}": {".": {}, "f:image": {}}}},
        });
        assert_eq!(
            Fields::from_json(&fields).expect("fields").to_json(),
            fields
        );
        // Other clients can write the same differently.
        let other = json!({"f:a": {"k:{ \"b\": 1, \"a\": 2 }": null, "z:new": {}}});
        assert_eq!(
            Fields::from_json(&other).expect("fields").to_json(),
            json!({"f:a": {"k:{\"a\":2,\"b\":1}": {}}})
        );
        for wrong in [
            json!({"f": {}}),
            json!({"spec": {}}),
            json!({"k:1": {}}),
            json!({"v:": {}}),
            json!({"f:a": 1}),
            json!([]),
        ] {
            assert!(Fields::from_json(&wrong).is_err(), "{wrong}");
        }
    }
}
