//! What applies to the objects of one type. Types of the server have functions for it, and types
//! that users define have a schema.

use std::sync::Arc;

use serde_json::Value;

use super::custom::{Definition, Types};
use super::error::Cause;
use super::resource::Resource;
use super::structural::{self, Schema};
use super::validations;
use super::{ApiError, FieldValidation, check_fields, report_fields};

/// A type as it is at the start of a request.
pub(super) struct Rules {
    pub resource: &'static Resource,
    pub definition: Option<Arc<Definition>>,
}

impl Rules {
    pub(super) fn new(resource: &'static Resource, types: &Types) -> Result<Self, ApiError> {
        let definition = types.definition(resource).cloned();
        let is_known = resource.custom.is_none()
            || definition
                .as_ref()
                .is_some_and(|definition| definition.schema(resource).is_some());
        // Somebody deleted the definition in the meantime.
        if !is_known {
            return Err(ApiError::unknown_path());
        }
        Ok(Self {
            resource,
            definition,
        })
    }

    pub(super) fn schema(&self) -> Option<&Schema> {
        self.definition.as_ref()?.schema(self.resource)
    }

    /// Bring a stored object into the version of this type.
    pub(super) fn present(&self, mut object: Value) -> Value {
        if let Some(definition) = &self.definition {
            definition.present(self.resource, &mut object);
        }
        object
    }

    /// Bring an object into the version in which objects are stored.
    pub(super) fn store(&self, object: &mut Value) {
        if let Some(definition) = &self.definition {
            object["apiVersion"] = definition.stored().api_version().into();
        }
    }

    /// Whether a stored object already has the version in which new objects are stored.
    pub(super) fn is_current(&self, stored: &Value) -> bool {
        let Some(definition) = &self.definition else {
            return true;
        };
        stored["apiVersion"] == definition.stored().api_version()
    }

    /// Check the fields of a request, and remove those that a custom type does not have. Returns
    /// warnings.
    pub(super) fn check(
        &self,
        document: &mut Value,
        old: Option<&Value>,
        validation: FieldValidation,
        duplicates: &[String],
    ) -> Result<Vec<String>, ApiError> {
        let Some(schema) = self.schema() else {
            return check_fields(self.resource, document, old, validation, duplicates);
        };
        let kind = self.resource.kind;
        let mut unknown = structural::prune_metadata(document).map_err(|error| {
            let version = self.resource.version();
            let message = format!("{kind} in version {version:?} cannot be handled: {error}");
            ApiError::bad_request(message)
        })?;
        unknown.extend(schema.prune_object(document));
        report_fields(self.resource, unknown, validation, duplicates)
    }

    pub(super) fn set_defaults(&self, document: &mut Value) {
        match self.schema() {
            Some(schema) => schema.set_defaults(document),
            None => (self.resource.set_defaults)(document),
        }
    }

    pub(super) fn validate(&self, new: &Value, old: Option<&Value>, causes: &mut Vec<Cause>) {
        match self.schema() {
            Some(schema) => {
                schema.validate(new, old, "", causes);
                // Rules rely on the types of the values.
                if causes.is_empty() {
                    validations::validate(schema, new, old, causes);
                }
            }
            None => (self.resource.validate)(new, causes),
        }
    }

    /// Whether the generation of an object has to increase.
    pub(super) fn is_new_generation(&self, new: &Value, old: &Value) -> bool {
        if self.definition.is_none() {
            // Configurations of webhooks have no specification.
            let is_new = ["spec", "webhooks"]
                .iter()
                .any(|key| new.get(key) != old.get(key));
            return self.resource.has_generation && is_new;
        }
        let is_counted = |key: &str| {
            !["metadata", "apiVersion", "kind"].contains(&key)
                && !(key == "status" && self.resource.has_status)
        };
        let both = [(new, old), (old, new)];
        both.iter().any(|(one, other)| {
            let fields = one.as_object().into_iter().flatten();
            fields
                .filter(|(key, _)| is_counted(key))
                .any(|(key, value)| other.get(key) != Some(value))
        })
    }
}
