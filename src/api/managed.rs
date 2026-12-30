//! Who set which fields of an object (`metadata.managedFields`), and server-side apply.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::document::{at, now_timestamp, remove_metadata, text};
use super::fields::{self, Fields, Shape};
use super::structural::Schema;
use super::{ApiError, EVENTS, Part, Resource, schema, validation};

/// How many users who do not apply have their own entry. Upstream has the same limit.
const MAX_UPDATERS: usize = 10;
/// Has the fields of older entries when there are too many.
const OLD_UPDATERS: &str = "ancient-changes";
/// Has the fields of objects that nobody tracked before.
const BEFORE: &str = "before-first-apply";
/// Applies on the side of the client keep the previous configuration there.
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
/// The only client whose applies on both sides belong together.
const KUBECTL: &str = "kubectl";

/// What the server assigns, and what identifies an object, belongs to nobody.
const WITHOUT_OWNER: [&[&str]; 12] = [
    &["apiVersion"],
    &["kind"],
    &["metadata"],
    &["metadata", "name"],
    &["metadata", "namespace"],
    &["metadata", "creationTimestamp"],
    &["metadata", "selfLink"],
    &["metadata", "uid"],
    &["metadata", "clusterName"],
    &["metadata", "generation"],
    &["metadata", "managedFields"],
    &["metadata", "resourceVersion"],
];

/// Who changes which part of an object.
#[derive(Clone, Copy)]
pub(super) struct Writer<'a> {
    pub resource: &'a Resource,
    pub manager: &'a str,
    pub part: Part,
    /// Only for types that users define.
    pub schema: Option<&'a Schema>,
}

/// One entry of `managedFields`.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    manager: String,
    subresource: String,
    is_apply: bool,
    time: Option<String>,
    fields: Fields,
}

impl Entry {
    fn is_same(&self, other: &Self) -> bool {
        (&self.manager, &self.subresource, self.is_apply)
            == (&other.manager, &other.subresource, other.is_apply)
    }

    fn describe(&self, api_version: &str) -> String {
        let mut result = format!("{:?}", self.manager);
        if !self.subresource.is_empty() {
            result += &format!(" with subresource {:?}", self.subresource);
        }
        if !self.is_apply {
            result += &format!(" using {api_version}");
        }
        result
    }
}

/// Read the entries for the version of the type that the server has.
fn read(resource: &Resource, object: &Value) -> Result<Vec<Entry>, String> {
    let api_version = resource.api_version();
    let entries = at(object, &["metadata", "managedFields"]);
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries.as_array().into_iter().flatten() {
        let get = |key| text(entry, &[key]).to_owned();
        let is_apply = match text(entry, &["operation"]) {
            "Apply" => true,
            "Update" => false,
            other => return Err(format!("the operation {other:?} is unknown")),
        };
        if get("apiVersion").is_empty() || get("fieldsType") != "FieldsV1" {
            return Err("apiVersion and fieldsType FieldsV1 are necessary".to_owned());
        }
        let fields = match &entry["fieldsV1"] {
            Value::Null => Fields::default(),
            fields => Fields::from_json(fields)?,
        };
        // Fields have the same names in all versions of a custom type.
        let is_known = match &resource.custom {
            Some(_) => text(entry, &["apiVersion"]).split('/').next() == Some(resource.group),
            None => get("apiVersion") == api_version,
        };
        if !is_known || fields.is_empty() {
            continue;
        }
        if !seen.insert((get("manager"), get("subresource"), is_apply)) {
            continue;
        }
        let entry = Entry {
            manager: get("manager"),
            subresource: get("subresource"),
            is_apply,
            time: Some(get("time")).filter(|time| !time.is_empty()),
            fields,
        };
        result.push(entry);
    }
    Ok(result)
}

/// Entries for another version of a type of the server. They are kept as they are, because their
/// fields have other names.
fn others(resource: &Resource, object: &Value) -> Vec<Value> {
    if !resource.is_versioned() {
        return Vec::new();
    }
    let api_version = resource.api_version();
    let entries = at(object, &["metadata", "managedFields"]).as_array();
    let entries = entries.into_iter().flatten().filter(|entry| {
        let version = text(entry, &["apiVersion"]);
        version != api_version && version.split('/').next() == Some(resource.group)
    });
    entries.cloned().collect()
}

/// Null if nobody owns anything.
fn write(resource: &Resource, mut entries: Vec<Entry>, others: Vec<Value>) -> Value {
    if entries.is_empty() && others.is_empty() {
        return Value::Null;
    }
    entries.sort_by(|a, b| {
        let key = |entry: &Entry| {
            (
                !entry.is_apply,
                entry.time.clone(),
                entry.manager.clone(),
                entry.subresource.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    let api_version = resource.api_version();
    let entries = entries.into_iter().map(|entry| {
        let operation = if entry.is_apply { "Apply" } else { "Update" };
        let mut result = json!({
            "manager": entry.manager,
            "operation": operation,
            "apiVersion": api_version,
            "fieldsType": "FieldsV1",
            "fieldsV1": entry.fields.to_json(),
        });
        if let Some(time) = entry.time {
            result["time"] = time.into();
        }
        if !entry.subresource.is_empty() {
            result["subresource"] = entry.subresource.into();
        }
        result
    });
    let mut entries: Vec<Value> = entries.collect();
    if !others.is_empty() {
        entries.extend(others);
        entries.sort_by_cached_key(|entry| {
            let get = |key| text(entry, &[key]).to_owned();
            (
                get("operation") != "Apply",
                get("time"),
                get("manager"),
                get("subresource"),
            )
        });
    }
    entries.into()
}

pub(super) fn subresource(part: Part) -> &'static str {
    match part {
        Part::Main => "",
        Part::Status => "status",
        Part::EphemeralContainers => "ephemeralcontainers",
        Part::Scale => "scale",
        Part::Finalizers => "finalize",
        Part::Approval => "approval",
        Part::Resize => "resize",
    }
}

impl<'a> Writer<'a> {
    fn shape(&self) -> Option<Shape<'a>> {
        if let Some(schema) = self.schema {
            return Some(Shape::Custom(schema, true));
        }
        let (group, version) = (self.resource.group, self.resource.version());
        Shape::root(&schema::message_name(group, version, self.resource.kind))
    }

    fn entry(&self, is_apply: bool, fields: Fields) -> Entry {
        Entry {
            manager: self.manager.to_owned(),
            subresource: subresource(self.part).to_owned(),
            is_apply,
            time: Some(now_timestamp()),
            fields,
        }
    }

    /// Leave out what a request cannot change.
    fn only_part(&self, mut fields: Fields) -> Fields {
        match self.part {
            Part::Main if self.resource.has_status => {
                fields.take("status");
                fields
            }
            Part::Main | Part::Scale | Part::Finalizers => fields,
            Part::Status | Part::Approval => {
                let mut result = Fields::default();
                result.restore("status", fields.take("status"));
                let mut metadata = fields.take("metadata");
                let mut kept = Fields::default();
                for key in ["labels", "annotations"] {
                    kept.restore(key, metadata.take(key));
                }
                result.restore("metadata", kept);
                result
            }
            Part::Resize => {
                let mut taken = fields.take("spec");
                let mut spec = Fields::default();
                for list in ["containers", "initContainers"] {
                    let items = taken
                        .take(list)
                        .only_in_items(&["resources", "resizePolicy"]);
                    spec.restore(list, items);
                }
                let mut result = Fields::default();
                result.restore("spec", spec);
                result
            }
            Part::EphemeralContainers => {
                let containers = fields.take("spec").take("ephemeralContainers");
                let mut spec = Fields::default();
                spec.restore("ephemeralContainers", containers);
                let mut result = Fields::default();
                result.restore("spec", spec);
                result
            }
        }
    }

    /// Get the fields and their owners after a new object was created.
    pub(super) fn after_creation(&self, new: &Value) -> Value {
        // Would need more space than the events themselves, and nobody applies events.
        if self.resource.is(&EVENTS) {
            return Value::Null;
        }
        let entries = self.track(&json!({}), new, Vec::new());
        entries.map_or(Value::Null, |entries| {
            write(self.resource, entries, Vec::new())
        })
    }

    /// Get the fields and their owners after an object changed. `requested` is what the new object
    /// said about them.
    pub(super) fn after_update(&self, old: &Value, new: &Value, requested: &Value) -> Value {
        let present = at(old, &["metadata", "managedFields"]).clone();
        let is_reset = match requested.as_array().map(Vec::as_slice) {
            Some([]) => true,
            Some([entry]) => entry.as_object().is_some_and(Map::is_empty),
            _ => false,
        };
        if is_reset && self.part == Part::Main {
            return Value::Null;
        }
        let mut entries = Vec::new();
        if self.part == Part::Main {
            let requested = json!({"metadata": {"managedFields": requested}});
            // Clients that do not understand the field must not damage it.
            entries = read(self.resource, &requested).unwrap_or_default();
        }
        if entries.is_empty() {
            entries = read(self.resource, old).unwrap_or_default();
        }
        let others = others(self.resource, old);
        // Nobody asked for it since the object exists.
        if entries.is_empty() && others.is_empty() {
            return Value::Null;
        }
        let entries = self.track(old, new, entries);
        entries.map_or(present, |entries| write(self.resource, entries, others))
    }

    /// Move the fields that changed to this writer.
    fn track(
        &self,
        old: &Value,
        new: &Value,
        mut entries: Vec<Entry>,
    ) -> Result<Vec<Entry>, String> {
        let shape = self.shape().ok_or("the type is unknown")?;
        let changes = fields::compare(shape, old, new)?;
        let removed = self.only_part(changes.removed);
        let set = self.only_part(changes.added.union(&changes.modified));
        for entry in &mut entries {
            entry.fields = entry.fields.minus(&set).minus(&removed);
        }
        let set = set.minus(&Fields::of(&WITHOUT_OWNER));
        if !set.is_empty() {
            let mut own = self.entry(false, set);
            if let Some(position) = entries.iter().position(|entry| entry.is_same(&own)) {
                let previous = entries.swap_remove(position);
                own.fields = own.fields.union(&previous.fields);
            }
            entries.push(own);
        }
        entries.retain(|entry| !entry.fields.is_empty());
        Ok(limit(entries))
    }

    /// Put a configuration into an object, which can be empty. The result contains the fields and
    /// their owners.
    pub(super) fn apply(
        &self,
        old: &Value,
        config: &Value,
        force: bool,
    ) -> Result<Value, ApiError> {
        let invalid = |error| ApiError::bad_request(format!("cannot apply the object: {error}"));
        let shape = self
            .shape()
            .ok_or_else(|| ApiError::bad_request("objects of this type cannot be applied"))?;
        if !at(config, &["metadata", "managedFields"]).is_null() {
            return Err(ApiError::bad_request("metadata.managedFields must be nil"));
        }
        let mut config = config.clone();
        // Templates of clients contain it, but it does not mean anything.
        if at(&config, &["metadata", "creationTimestamp"]).is_null() {
            remove_metadata(&mut config, "creationTimestamp");
        }
        let mut live = old.clone();
        remove_metadata(&mut live, "managedFields");

        let mut entries = read(self.resource, old).unwrap_or_default();
        let mut others = others(self.resource, old);
        let has_others = !others.is_empty();
        // A configuration in another version replaces the one of the same manager.
        others.retain(|entry| {
            let get = |key| text(entry, &[key]);
            !(get("operation") == "Apply"
                && get("manager") == self.manager
                && get("subresource") == subresource(self.part))
        });
        let is_new = text(old, &["metadata", "uid"]).is_empty();
        // Owners in the other version are known, but their fields have other names.
        if entries.is_empty() && !has_others && !is_new {
            let before = Writer {
                manager: BEFORE,
                ..*self
            };
            entries = before
                .track(&json!({}), &live, Vec::new())
                .map_err(invalid)?;
        }

        let merged = fields::merge(shape, &live, &config).map_err(invalid)?;
        let applied = fields::collect(shape, &config).map_err(invalid)?;
        let mut own = self.entry(true, self.only_part(applied));
        let previous = entries.iter().position(|entry| entry.is_same(&own));
        let previous = previous.map(|position| entries.swap_remove(position));
        let mut new = match &previous {
            None => merged,
            Some(previous) => {
                let mut all = own.fields.clone();
                for entry in &entries {
                    all.add(&entry.fields);
                }
                prune(shape, &merged, &previous.fields, &all).map_err(invalid)?
            }
        };

        let changes = fields::compare(shape, &live, &new).map_err(invalid)?;
        let set = self.only_part(changes.added.union(&changes.modified));
        let removed = self.only_part(changes.removed);
        if !force {
            // Fields of others are only removed if the configuration has null for them.
            let touched = set.union(&removed);
            let mut conflicts: Vec<_> = entries
                .iter()
                .map(|entry| (entry, entry.fields.intersection(&touched)))
                .collect();
            if self.manager == KUBECTL {
                let allowed = last_applied(self.resource, shape, &live).unwrap_or_default();
                for (_, fields) in &mut conflicts {
                    *fields = fields.minus(&allowed);
                }
            }
            let api_version = self.resource.api_version();
            let conflicts: Vec<_> = conflicts
                .into_iter()
                .filter(|(_, fields)| !fields.is_empty())
                .map(|(entry, fields)| (entry.describe(&api_version), fields.paths()))
                .collect();
            if !conflicts.is_empty() {
                return Err(conflict(conflicts));
            }
        }
        for entry in &mut entries {
            entry.fields = entry.fields.minus(&set).minus(&removed);
        }
        own.fields = own.fields.minus(&Fields::of(&WITHOUT_OWNER));
        // Applying the same again should not change anything.
        if let Some(previous) = previous
            && new == live
            && previous.fields == own.fields
        {
            own.time = previous.time;
        }
        entries.push(own);
        entries.retain(|entry| !entry.fields.is_empty());

        if self.manager == KUBECTL
            && !text(&new, &["metadata", "annotations", LAST_APPLIED]).is_empty()
        {
            let annotations = config.pointer_mut("/metadata/annotations");
            if let Some(annotations) = annotations.and_then(Value::as_object_mut) {
                annotations.remove(LAST_APPLIED);
            }
            let annotations = &mut new["metadata"]["annotations"];
            annotations[LAST_APPLIED] = format!("{config}\n").into();
            // Applies on the side of the client are not possible anymore, but all others are.
            if validation::annotations_size(annotations) > validation::MAX_ANNOTATIONS
                && let Some(annotations) = annotations.as_object_mut()
            {
                annotations.remove(LAST_APPLIED);
            }
        }
        let managed = write(self.resource, entries, others);
        if !managed.is_null() {
            new["metadata"]["managedFields"] = managed;
        }
        Ok(new)
    }
}

/// Whether two versions of an object only differ in the times of their entries.
pub(super) fn is_unchanged(old: &Value, new: &Value) -> bool {
    /// Compare maps, but one entry with a function.
    fn compare(old: &Value, new: &Value, special: &str, inner: fn(&Value, &Value) -> bool) -> bool {
        let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
            return old == new;
        };
        old.len() == new.len()
            && old.iter().all(|(key, value)| match new.get(key) {
                Some(other) if key == special => inner(value, other),
                other => other == Some(value),
            })
    }
    fn entries(value: &Value) -> Vec<Value> {
        let mut entries = value.as_array().cloned().unwrap_or_default();
        for entry in &mut entries {
            entry["time"] = Value::Null;
        }
        entries
    }
    compare(old, new, "metadata", |old, new| {
        compare(old, new, "managedFields", |old, new| {
            let (mut old, mut new) = (entries(old), entries(new));
            // They are sorted by time.
            for entries in [&mut old, &mut new] {
                entries.sort_by_cached_key(ToString::to_string);
            }
            old == new
        })
    })
}

/// Combine the oldest entries if there are too many. Entries of applies remain.
fn limit(mut entries: Vec<Entry>) -> Vec<Entry> {
    let count = entries.iter().filter(|entry| !entry.is_apply).count();
    if count <= MAX_UPDATERS {
        return entries;
    }
    entries.sort_by(|a, b| (a.is_apply, &a.time).cmp(&(b.is_apply, &b.time)));
    let rest = entries.split_off(count - MAX_UPDATERS + 1);
    let time = entries.last().and_then(|entry| entry.time.clone());
    let mut fields = Fields::default();
    for entry in &entries {
        fields.add(&entry.fields);
    }
    let mut combined = Entry {
        manager: OLD_UPDATERS.to_owned(),
        subresource: String::new(),
        is_apply: false,
        time,
        fields,
    };
    let mut result = Vec::with_capacity(rest.len() + 1);
    for entry in rest {
        if entry.is_same(&combined) {
            combined.fields.add(&entry.fields);
        } else {
            result.push(entry);
        }
    }
    result.push(combined);
    result
}

/// Remove what the previous configuration had, unless somebody owns it now.
fn prune(shape: Shape, merged: &Value, previous: &Fields, owned: &Fields) -> Result<Value, String> {
    let named = |fields: &Fields| fields::with_parents(shape, fields);
    let previous = named(previous);
    let all = named(&fields::collect(shape, merged)?);
    let rest = fields::remove(shape, merged, &previous);
    let rest = named(&fields::collect(shape, &rest)?);
    // Others can own something inside of what was removed.
    let rest = fields::remove(shape, merged, &all.minus(&rest.union(&named(owned))));
    let rest = named(&fields::collect(shape, &rest)?);
    // What belongs to nobody stays.
    let gone = all.minus(&rest).intersection(&previous);
    Ok(fields::remove(shape, merged, &gone))
}

/// The fields that kubectl applied without the help of the server and that nobody changed since.
/// kubectl may take them over.
fn last_applied(resource: &Resource, shape: Shape, live: &Value) -> Option<Fields> {
    let last = text(live, &["metadata", "annotations", LAST_APPLIED]);
    let last: Value = serde_json::from_str(last).ok()?;
    if text(&last, &["apiVersion"]) != resource.api_version() {
        return None;
    }
    let changes = fields::compare(shape, &last, live).ok()?;
    let fields = fields::collect(shape, &last).ok()?;
    let changed = changes.added.union(&changes.modified);
    Some(fields.minus(&changed).minus(&changes.removed))
}

/// Explain who owns the fields with other values.
fn conflict(mut conflicts: Vec<(String, Vec<String>)>) -> ApiError {
    conflicts.sort();
    let count: usize = conflicts.iter().map(|(_, paths)| paths.len()).sum();
    let text = match conflicts.as_slice() {
        [(manager, paths)] if count == 1 => {
            format!("1 conflict: conflict with {manager}: {}", paths[0])
        }
        several => {
            let lines = several.iter().flat_map(|(manager, paths)| {
                let paths = paths.iter().map(|path| format!("- {path}"));
                std::iter::once(format!("conflicts with {manager}:")).chain(paths)
            });
            format!(
                "{count} conflicts: {}",
                lines.collect::<Vec<_>>().join("\n")
            )
        }
    };
    let causes = conflicts.iter().flat_map(|(manager, paths)| {
        paths.iter().map(move |path| {
            json!({
                "reason": "FieldManagerConflict",
                "message": format!("conflict with {manager}"),
                "field": path,
            })
        })
    });
    let causes: Vec<_> = causes.collect();
    let mut error = ApiError::new(409, "Conflict", format!("Apply failed with {text}"));
    error.details = Some(json!({"causes": causes}));
    error
}
