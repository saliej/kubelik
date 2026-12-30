//! Objects of custom types in other versions than the stored one.

use std::time::Duration;

use serde_json::{Value, json};

use super::custom::Definition;
use super::document::{at, items, new_uid, remove_metadata, set_metadata, text};
use super::resource::Resource;
use super::rules::Rules;
use super::{ApiError, Registry, validation};

/// How long a webhook may need for all objects of a request, as in upstream.
const TIMEOUT: Duration = Duration::from_secs(30);

impl Registry {
    /// Bring stored objects into the version of a type. Objects without a definition stay as they
    /// are.
    pub(crate) fn present(
        &self,
        resource: &'static Resource,
        objects: Vec<Value>,
    ) -> Result<Vec<Value>, ApiError> {
        match self.rules(resource) {
            Ok(rules) => self.present_with(&rules, objects),
            Err(_) => Ok(objects),
        }
    }

    pub(super) fn present_with(
        &self,
        rules: &Rules,
        objects: Vec<Value>,
    ) -> Result<Vec<Value>, ApiError> {
        let Some(definition) = &rules.definition else {
            let Some(conversion) = rules.resource.conversion else {
                return Ok(objects);
            };
            return Ok(objects.into_iter().map(conversion.from_stored).collect());
        };
        let objects = self.convert_all(definition, rules.resource, objects)?;
        let objects = objects.into_iter();
        Ok(objects.map(|object| rules.present(object)).collect())
    }

    pub(super) fn present_one(&self, rules: &Rules, object: Value) -> Result<Value, ApiError> {
        let mut objects = self.present_with(rules, vec![object])?;
        Ok(objects.pop().unwrap_or_default())
    }

    /// Whether a webhook has to bring new objects into the version in which they are stored.
    pub(super) fn needs_webhook(&self, rules: &Rules) -> bool {
        let definition = rules.definition.as_ref();
        definition.is_some_and(|definition| {
            definition.webhook.is_some()
                && definition.stored().version() != rules.resource.version()
        })
    }

    /// Bring an object into the version in which objects are stored.
    pub(super) fn to_stored(&self, rules: &Rules, object: Value) -> Result<Value, ApiError> {
        let Some(definition) = &rules.definition else {
            return Ok(match rules.resource.conversion {
                Some(conversion) => (conversion.to_stored)(object),
                None => object,
            });
        };
        let mut objects = self.convert_all(definition, definition.stored(), vec![object])?;
        Ok(objects.pop().unwrap_or_default())
    }

    /// Change the version of objects, with the webhook of the type if it has one. All other types
    /// have the same fields in all versions.
    fn convert_all(
        &self,
        definition: &Definition,
        to: &Resource,
        mut objects: Vec<Value>,
    ) -> Result<Vec<Value>, ApiError> {
        let api_version = to.api_version();
        let is_different = |object: &&mut Value| object["apiVersion"] != *api_version;
        let Some(webhook) = &definition.webhook else {
            for object in &mut objects {
                object["apiVersion"] = api_version.as_str().into();
            }
            return Ok(objects);
        };
        let mut wanted: Vec<_> = objects.iter_mut().filter(is_different).collect();
        let Some(first) = wanted.first() else {
            return Ok(objects);
        };
        let name = format!(
            "conversion webhook for {}, Kind={}",
            text(first, &["apiVersion"]),
            to.kind
        );
        let failed = |error: String| {
            let message = format!("{name} failed: {error}");
            ApiError::new(500, "InternalError", message)
        };
        let versions = items(&webhook["conversionReviewVersions"]).iter();
        let version = versions
            .filter_map(Value::as_str)
            .find(|version| ["v1", "v1beta1"].contains(version));
        let version = version.unwrap_or("v1");
        let question = json!({
            "kind": "ConversionReview",
            "apiVersion": format!("apiextensions.k8s.io/{version}"),
            "request": {
                "uid": new_uid(),
                "desiredAPIVersion": api_version,
                "objects": wanted,
            },
        });
        let answer = self.call(&webhook["clientConfig"], &question, TIMEOUT);
        let mut answer = answer.map_err(|error| error.describe(failed))?;
        check_answer(&question, &answer, version == "v1").map_err(failed)?;
        let converted = answer["response"]["convertedObjects"].take();
        let Value::Array(converted) = converted else {
            return Err(failed("no objects returned".to_owned()));
        };
        if converted.len() != wanted.len() {
            let (count, expected) = (converted.len(), wanted.len());
            let error = format!("it returned {count} objects, expected {expected}");
            return Err(failed(error));
        }
        for (index, (old, new)) in wanted.iter_mut().zip(converted).enumerate() {
            let new = accept(old, new, &api_version);
            **old = new.map_err(|error| {
                failed(format!(
                    "it returned an invalid object at index {index}: {error}"
                ))
            })?;
        }
        Ok(objects)
    }
}

fn check_answer(question: &Value, answer: &Value, is_strict: bool) -> Result<(), String> {
    let response = &answer["response"];
    if !response.is_object() {
        return Err("no response provided".to_owned());
    }
    if is_strict {
        for key in ["apiVersion", "kind"] {
            if answer[key] != question[key] {
                let (wanted, found) = (&question[key], &answer[key]);
                return Err(format!("expected {key} {wanted}, got {found}"));
            }
        }
        let uid = &question["request"]["uid"];
        if response["uid"] != *uid {
            let found = &response["uid"];
            return Err(format!("expected response.uid={uid}, got {found}"));
        }
    }
    match (
        text(response, &["result", "status"]),
        text(response, &["result", "message"]),
    ) {
        ("Success", _) => Ok(()),
        (status, "") => Err(format!(
            "response.result.status was '{status}', not 'Success'"
        )),
        (_, message) => Err(message.to_owned()),
    }
}

/// Check a converted object. Webhooks can only change the labels and annotations of the metadata.
fn accept(old: &Value, mut new: Value, api_version: &str) -> Result<Value, String> {
    if new["apiVersion"] != api_version {
        let found = &new["apiVersion"];
        return Err(format!(
            "invalid groupVersion (expected {api_version}, received {found})"
        ));
    }
    if new["kind"] != old["kind"] {
        return Err("must have the same kind".to_owned());
    }
    for key in ["name", "namespace", "uid"] {
        let path = ["metadata", key];
        if text(&new, &path) != text(old, &path) {
            return Err(format!("must have the same {key}"));
        }
    }
    let changed = new["metadata"].take();
    new["metadata"] = old["metadata"].clone();
    for key in ["labels", "annotations"] {
        match &changed[key] {
            Value::Null => remove_metadata(&mut new, key),
            entries => {
                let is_valid = entries
                    .as_object()
                    .is_some_and(|entries| entries.values().all(Value::is_string));
                if !is_valid {
                    return Err(format!("metadata.{key} must only contain strings"));
                }
                set_metadata(&mut new, key, entries.clone());
            }
        }
    }
    let mut causes = Vec::new();
    let labels = at(&new, &["metadata", "labels"]);
    if *labels != *at(old, &["metadata", "labels"]) {
        validation::labels(labels, "metadata.labels", &mut causes);
    }
    match causes.first() {
        Some(cause) => Err(format!("{}: {}", cause.field, cause.message)),
        None => Ok(new),
    }
}
