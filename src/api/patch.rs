//! JSON patch (RFC 6902), JSON merge patch (RFC 7386), and Kubernetes strategic merge patch.

use json_patch::PatchOperation;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::document::items;
use super::{ApiError, PatchType};
use crate::datastore::{MAX_DEPTH, MAX_SIZE, depth};

/// Upstream has the same limit.
const MAX_OPERATIONS: usize = 10_000;

/// Change a document in the way that the type of the patch demands.
pub(super) fn apply(target: &mut Value, kind: PatchType, patch: &Value) -> Result<(), ApiError> {
    match kind {
        PatchType::Merge if patch.is_object() => merge(target, patch),
        PatchType::Merge => {
            return Err(ApiError::bad_request("the patch must be an object"));
        }
        PatchType::Json => {
            json(target, patch).map_err(|error| ApiError::new(422, "Invalid", error.message))?;
        }
        PatchType::Apply { .. } => {
            let message = "server-side apply is not supported for this type or subresource";
            return Err(ApiError::new(415, "UnsupportedMediaType", message));
        }
        PatchType::Strategic => strategic(target, patch)
            .map_err(|error| ApiError::bad_request(format!("invalid patch: {error}")))?,
    }
    Ok(())
}

/// Apply a JSON merge patch: null removes a field, objects merge, everything else replaces.
pub(super) fn merge(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Value::Object(target) = target {
        for (key, value) in patch {
            if value.is_null() {
                target.remove(key);
            } else {
                merge(target.entry(key.as_str()).or_insert(Value::Null), value);
            }
        }
    }
}

/// Why a list of operations cannot be applied.
#[derive(Debug)]
pub(super) struct Problem {
    pub message: String,
    /// The object does not have the content that the patch expects.
    pub is_test: bool,
}

impl From<String> for Problem {
    fn from(message: String) -> Self {
        Self {
            message,
            is_test: false,
        }
    }
}

/// Apply a list of operations. Either all of them succeed or the target is not changed.
///
/// A few operations could build a document that is much larger or deeper than the patch, by copying
/// what they created before.
pub(super) fn json(target: &mut Value, patch: &Value) -> Result<(), Problem> {
    let operations: json_patch::Patch =
        Deserialize::deserialize(patch).map_err(|error| format!("invalid JSON patch: {error}"))?;
    if operations.len() > MAX_OPERATIONS {
        return Err(format!("the patch has more than {MAX_OPERATIONS} operations").into());
    }
    let levels = |pointer: &str| pointer.matches('/').count();
    let mut result = target.clone();
    let mut copied = 0;
    // Never less than the actual depth.
    let mut limit = depth(&result);
    for operation in operations.iter() {
        limit = limit.max(match operation {
            PatchOperation::Add(add) => levels(add.path.as_str()) + depth(&add.value),
            PatchOperation::Replace(replace) => {
                levels(replace.path.as_str()) + depth(&replace.value)
            }
            PatchOperation::Move(moved) => levels(moved.path.as_str()) + limit,
            PatchOperation::Copy(copy) => {
                let value = result.pointer(copy.from.as_str()).unwrap_or(&Value::Null);
                copied += value.to_string().len();
                if copied > MAX_SIZE {
                    return Err("the patch copies too much".to_owned().into());
                }
                levels(copy.path.as_str()) + depth(value)
            }
            PatchOperation::Remove(_) | PatchOperation::Test(_) => 0,
        });
        json_patch::patch(&mut result, std::slice::from_ref(operation)).map_err(|error| {
            Problem {
                is_test: matches!(error.kind, json_patch::PatchErrorKind::TestFailed),
                message: error.to_string(),
            }
        })?;
        if limit > MAX_DEPTH {
            limit = depth(&result);
        }
        if limit > MAX_DEPTH {
            return Err("the patch nests values too deeply".to_owned().into());
        }
    }
    *target = result;
    Ok(())
}

/// How a strategic merge patch combines a list.
enum ListStrategy {
    Replace,
    /// Entries are objects, identified by this field.
    MergeBy(&'static str),
    /// Entries are plain values, treated as a set.
    Union,
}

/// The strategies that Kubernetes declares for the fields of the supported types.
fn list_strategy(path: &[&str]) -> ListStrategy {
    use ListStrategy::{MergeBy, Replace, Union};
    match path {
        // Workloads contain the description of a Pod.
        ["spec", "template", pod @ ..] | ["template", pod @ ..] => list_strategy(pod),
        ["spec", "jobTemplate", job @ ..] => list_strategy(job),
        // Only Services have this field.
        ["spec", "ports"] => MergeBy("port"),
        ["secrets"] => MergeBy("name"),
        ["metadata", "ownerReferences"] => MergeBy("uid"),
        ["metadata", "finalizers"] => Union,
        ["status", "conditions"] => MergeBy("type"),
        ["status", "addresses"] => MergeBy("type"),
        ["status", "podIPs" | "hostIPs"] => MergeBy("ip"),
        ["spec", "podCIDRs"] => Union,
        [
            "spec",
            "containers" | "initContainers" | "ephemeralContainers",
            rest @ ..,
        ] => match rest {
            [] | ["env"] => MergeBy("name"),
            ["ports"] => MergeBy("containerPort"),
            ["volumeMounts"] => MergeBy("mountPath"),
            ["volumeDevices"] => MergeBy("devicePath"),
            _ => Replace,
        },
        [
            "spec",
            "volumes" | "imagePullSecrets" | "schedulingGates" | "resourceClaims",
        ] => MergeBy("name"),
        ["spec", "hostAliases"] => MergeBy("ip"),
        ["spec", "topologySpreadConstraints"] => MergeBy("topologyKey"),
        _ => Replace,
    }
}

/// Apply a strategic merge patch, which merges lists by key and supports `$` directives.
pub(super) fn strategic(target: &mut Value, patch: &Value) -> Result<(), String> {
    if !patch.is_object() {
        return Err("the patch must be an object".to_owned());
    }
    strategic_at(target, patch, &mut Vec::new())
}

fn strategic_at<'a>(
    target: &mut Value,
    patch: &'a Value,
    path: &mut Vec<&'a str>,
) -> Result<(), String> {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return Ok(());
    };
    match directive(patch)? {
        Some("replace") => {
            let mut value = Value::Object(patch.clone());
            strip_directives(&mut value);
            *target = value;
            return Ok(());
        }
        Some("delete") => {
            *target = Value::Object(Map::new());
            return Ok(());
        }
        _ => {}
    }
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(target) = target else {
        return Ok(());
    };

    if let Some(retained) = patch.get("$retainKeys") {
        let retained = retained.as_array().ok_or("$retainKeys must be a list")?;
        target.retain(|key, _| retained.iter().any(|name| name == key.as_str()));
    }
    for (key, removed) in patch {
        if let Some(field) = key.strip_prefix("$deleteFromPrimitiveList/") {
            let removed = removed
                .as_array()
                .ok_or("$deleteFromPrimitiveList must be a list")?;
            if let Some(list) = target.get_mut(field).and_then(Value::as_array_mut) {
                list.retain(|item| !removed.contains(item));
            }
        }
    }
    let originals: Vec<_> = patch
        .keys()
        .filter_map(|key| key.strip_prefix("$setElementOrder/"))
        .map(|field| items(target.get(field).unwrap_or(&Value::Null)).to_vec())
        .collect();
    for (key, value) in patch.iter().filter(|(key, _)| !key.starts_with('$')) {
        if value.is_null() {
            target.remove(key);
            continue;
        }
        path.push(key);
        match value {
            Value::Array(items) => merge_list(target, key, items, path)?,
            _ => strategic_at(
                target.entry(key.as_str()).or_insert(Value::Null),
                value,
                path,
            )?,
        }
        path.pop();
    }
    let orders = patch
        .iter()
        .filter_map(|(key, order)| Some((key.strip_prefix("$setElementOrder/")?, order)));
    for ((field, order), original) in orders.zip(&originals) {
        if let Some(list) = target.get_mut(field).and_then(Value::as_array_mut) {
            path.push(field);
            let order = order.as_array().ok_or("$setElementOrder must be a list")?;
            sort_list(list, order, original, &list_strategy(path));
            path.pop();
        }
    }
    Ok(())
}

fn directive(patch: &Map<String, Value>) -> Result<Option<&str>, String> {
    match patch.get("$patch") {
        None => Ok(None),
        Some(Value::String(name)) if ["merge", "replace", "delete"].contains(&name.as_str()) => {
            Ok(Some(name))
        }
        Some(other) => Err(format!("unknown $patch directive {other}")),
    }
}

fn merge_list<'a>(
    target: &mut Map<String, Value>,
    key: &str,
    patch: &'a [Value],
    path: &mut Vec<&'a str>,
) -> Result<(), String> {
    // An entry with only this directive replaces the whole list.
    let replaces = |item: &Value| {
        item.as_object()
            .is_some_and(|item| item.len() == 1 && item.get("$patch") == Some(&"replace".into()))
    };
    let strategy = if patch.iter().any(replaces) {
        ListStrategy::Replace
    } else {
        list_strategy(path)
    };
    let mut list = match target.remove(key) {
        Some(Value::Array(list)) => list,
        _ => Vec::new(),
    };
    let original = list.clone();
    match strategy {
        ListStrategy::Replace => {
            list = patch
                .iter()
                .filter(|item| !replaces(item))
                .cloned()
                .collect();
            list.iter_mut().for_each(strip_directives);
        }
        ListStrategy::Union => {
            for item in patch {
                if !list.contains(item) {
                    list.push(item.clone());
                }
            }
        }
        ListStrategy::MergeBy(merge_key) => {
            for item in patch {
                let fields = item
                    .as_object()
                    .ok_or_else(|| format!("entries of {} must be objects", path.join(".")))?;
                let id = fields.get(merge_key).ok_or_else(|| {
                    format!("entries of {} need the field {merge_key}", path.join("."))
                })?;
                let position = list
                    .iter()
                    .position(|entry| entry.get(merge_key) == Some(id));
                match (directive(fields)?, position) {
                    (Some("delete"), Some(position)) => {
                        list.remove(position);
                    }
                    (Some("delete"), None) => {}
                    (_, Some(position)) => strategic_at(&mut list[position], item, path)?,
                    (_, None) => {
                        let mut entry = Value::Null;
                        strategic_at(&mut entry, item, path)?;
                        list.push(entry);
                    }
                }
            }
        }
    }
    if !matches!(strategy, ListStrategy::Replace) {
        sort_list(&mut list, patch, &original, &strategy);
    }
    target.insert(key.to_owned(), Value::Array(list));
    Ok(())
}

/// Put the listed entries into the given order. Like upstream, the other entries only come before
/// them if they did so in the original list. New entries are therefore as early as possible.
fn sort_list(list: &mut Vec<Value>, order: &[Value], original: &[Value], strategy: &ListStrategy) {
    let find = |list: &[Value], item: &Value| {
        list.iter().position(|other| match strategy {
            ListStrategy::MergeBy(key) => {
                other.get(key).is_some() && other.get(key) == item.get(key)
            }
            _ => other == item,
        })
    };
    let (mut listed, others): (Vec<_>, Vec<_>) = std::mem::take(list)
        .into_iter()
        .partition(|item| find(order, item).is_some());
    listed.sort_by_key(|item| find(order, item));
    let mut others = others.into_iter().peekable();
    for item in listed {
        let position = find(original, &item);
        while let Some(other) =
            others.next_if(|other| position.is_some() && find(original, other) < position)
        {
            list.push(other);
        }
        list.push(item);
    }
    list.extend(others);
}

fn strip_directives(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|key, _| !key.starts_with('$'));
            fields.values_mut().for_each(strip_directives);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_directives),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn patched(mut target: Value, patch: Value) -> Value {
        strategic(&mut target, &patch).expect("valid patch");
        target
    }

    #[test]
    fn merge_patch_follows_rfc_7386() {
        for (target, patch, expected) in [
            (json!({"a": "b"}), json!({"a": "c"}), json!({"a": "c"})),
            (
                json!({"a": "b", "b": 1}),
                json!({"a": null}),
                json!({"b": 1}),
            ),
            (json!({"a": ["b"]}), json!({"a": "c"}), json!({"a": "c"})),
            (
                json!({"a": [{"b": 1}]}),
                json!({"a": [1]}),
                json!({"a": [1]}),
            ),
            (
                json!({}),
                json!({"a": {"b": {"c": null}}}),
                json!({"a": {"b": {}}}),
            ),
            (json!(["a"]), json!({"a": 1}), json!({"a": 1})),
        ] {
            let mut result = target;
            merge(&mut result, &patch);
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn lists_merge_by_their_key() {
        let pod = json!({"spec": {"containers": [
            {"name": "a", "image": "a:1", "env": [{"name": "X", "value": "1"}], "args": ["1"]},
            {"name": "b", "image": "b:1"},
        ]}});
        let patch = json!({"spec": {"containers": [
            {"name": "a", "image": "a:2", "env": [{"name": "Y", "value": "2"}], "args": ["2"]},
            {"name": "b", "$patch": "delete"},
            {"name": "c", "image": "c:1"},
        ]}});
        assert_eq!(
            patched(pod, patch),
            json!({"spec": {"containers": [
                {
                    "name": "a",
                    "image": "a:2",
                    "env": [{"name": "Y", "value": "2"}, {"name": "X", "value": "1"}],
                    "args": ["2"],
                },
                {"name": "c", "image": "c:1"},
            ]}})
        );
    }

    #[test]
    fn lists_of_other_types_merge_by_their_key() {
        // What `kubectl apply` sends to change one port and to remove another.
        assert_eq!(
            patched(
                json!({"spec": {"ports": [
                    {"name": "http", "port": 80, "targetPort": 80},
                    {"name": "https", "port": 443},
                    {"name": "old", "port": 8080},
                ]}}),
                json!({"spec": {
                    "$setElementOrder/ports": [{"port": 80}, {"port": 443}],
                    "ports": [
                        {"port": 80, "targetPort": 8000},
                        {"$patch": "delete", "port": 8080},
                    ],
                }})
            ),
            json!({"spec": {"ports": [
                {"name": "http", "port": 80, "targetPort": 8000},
                {"name": "https", "port": 443},
            ]}})
        );
        // What `kubectl set image cronjob/x a=a:2` sends.
        let containers = |image: &str| json!([{"name": "a", "image": image, "command": ["x"]}]);
        let template =
            |containers: Value| json!({"template": {"spec": {"containers": containers}}});
        let job =
            |containers: Value| json!({"spec": {"jobTemplate": {"spec": template(containers)}}});
        let change = json!([{"name": "a", "image": "a:2"}]);
        assert_eq!(
            patched(job(containers("a:1")), job(change.clone())),
            job(containers("a:2"))
        );
        assert_eq!(
            patched(template(containers("a:1")), template(change)),
            template(containers("a:2"))
        );
    }

    #[test]
    fn json_patches_cannot_grow_without_limits() {
        let nested = |levels: usize| (0..levels).fold(json!(1), |value, _| json!([value]));
        let mut target = json!({"a": nested(60)});
        let inner = format!("/a{}", "/0".repeat(60));
        let deep = json!([{"op": "replace", "path": inner, "value": nested(60)}]);
        assert!(json(&mut target, &deep).is_err());
        let moved = json!([
            {"op": "add", "path": "/b", "value": nested(60)},
            {"op": "move", "from": "/b", "path": inner},
        ]);
        assert!(json(&mut target, &moved).is_err());
        let mut operations = vec![json!({"op": "add", "path": "/x", "value": {}})];
        for index in 0..60 {
            let path = format!("/x/{index}");
            operations.push(json!({"op": "copy", "from": "/x", "path": path}));
        }
        assert!(json(&mut target, &json!(operations)).is_err());
        assert_eq!(target, json!({"a": nested(60)}));
        // Many small moves are no problem.
        let moves: Vec<_> = (0..200)
            .flat_map(|_| {
                [
                    json!({"op": "move", "from": "/a", "path": "/b"}),
                    json!({"op": "move", "from": "/b", "path": "/a"}),
                ]
            })
            .collect();
        json(&mut target, &json!(moves)).expect("patch");
    }

    #[test]
    fn directives_replace_delete_and_retain() {
        assert_eq!(
            patched(
                json!({"spec": {"nodeSelector": {"a": "1"}}, "metadata": {"labels": {"x": "1"}}}),
                json!({
                    "spec": {"nodeSelector": {"$patch": "replace", "b": "2"}},
                    "metadata": {"labels": {"x": null}},
                })
            ),
            json!({"spec": {"nodeSelector": {"b": "2"}}, "metadata": {"labels": {}}})
        );
        assert_eq!(
            patched(
                json!({"spec": {"volumes": [{"name": "v", "emptyDir": {}}]}}),
                json!({"spec": {"volumes": [
                    {"name": "v", "$retainKeys": ["name", "hostPath"], "hostPath": {"path": "/x"}},
                ]}})
            ),
            json!({"spec": {"volumes": [{"name": "v", "hostPath": {"path": "/x"}}]}})
        );
        assert_eq!(
            patched(
                json!({"spec": {"containers": [{"name": "a"}]}}),
                json!({"spec": {"containers": [{"$patch": "replace"}, {"name": "b"}]}})
            ),
            json!({"spec": {"containers": [{"name": "b"}]}})
        );
    }

    #[test]
    fn primitive_lists_are_sets_and_can_be_ordered() {
        assert_eq!(
            patched(
                json!({"metadata": {"finalizers": ["a", "b"]}}),
                json!({"metadata": {
                    "$deleteFromPrimitiveList/finalizers": ["a"],
                    "$setElementOrder/finalizers": ["c", "b"],
                    "finalizers": ["b", "c"],
                }})
            ),
            json!({"metadata": {"finalizers": ["c", "b"]}})
        );
        assert_eq!(
            patched(
                json!({"spec": {"containers": [{"name": "a"}, {"name": "x"}, {"name": "b"}]}}),
                json!({"spec": {
                    "$setElementOrder/containers": [{"name": "b"}, {"name": "a"}],
                }})
            ),
            json!({"spec": {"containers": [{"name": "x"}, {"name": "b"}, {"name": "a"}]}})
        );
        // As in the documentation of `kubectl patch`.
        assert_eq!(
            patched(
                json!({"spec": {"containers": [{"name": "a"}, {"name": "b"}]}}),
                json!({"spec": {"containers": [{"name": "new"}]}})
            ),
            json!({"spec": {"containers": [{"name": "new"}, {"name": "a"}, {"name": "b"}]}})
        );
    }

    #[test]
    fn invalid_patches_are_reported() {
        for patch in [
            json!([]),
            json!({"$patch": "other"}),
            json!({"spec": {"containers": [{"image": "x"}]}}),
            json!({"spec": {"containers": ["x"]}}),
        ] {
            assert!(strategic(&mut json!({}), &patch).is_err(), "{patch}");
        }
    }

    #[test]
    fn json_patches_are_applied_completely_or_not_at_all() {
        let mut target = json!({"a": [1, 2]});
        let patch = json!([
            {"op": "test", "path": "/a/0", "value": 1},
            {"op": "add", "path": "/a/-", "value": 3},
        ]);
        json(&mut target, &patch).expect("patch");
        assert_eq!(target, json!({"a": [1, 2, 3]}));
        for patch in [
            json!([{"op": "remove", "path": "/a/0"}, {"op": "remove", "path": "/b"}]),
            json!([{"op": "remove", "path": "/a/0"}, {"op": "test", "path": "/a", "value": 1}]),
            json!([{"op": "unknown", "path": "/a"}]),
            json!({"a": 1}),
        ] {
            assert!(json(&mut target, &patch).is_err(), "{patch}");
            assert_eq!(target, json!({"a": [1, 2, 3]}));
        }
    }
}
