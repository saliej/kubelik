use serde_json::{Value, json};

use super::resource::Resource;
use crate::datastore::StoreError;

/// A failure that is reported to the client as a Kubernetes `Status` object.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub code: u16,
    pub reason: &'static str,
    pub message: String,
    pub details: Option<Value>,
    /// What continues a list whose first part is too old.
    pub next: Option<String>,
}

/// One violated rule in an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    pub field: String,
    pub reason: &'static str,
    pub message: String,
}

/// The reason for refusals of new objects in a namespace that is being deleted.
pub(super) const NAMESPACE_TERMINATING: &str = "NamespaceTerminating";

impl Cause {
    pub(super) fn required(field: impl Into<String>, detail: &str) -> Self {
        let separator = if detail.is_empty() { "" } else { ": " };
        Self {
            field: field.into(),
            reason: "FieldValueRequired",
            message: format!("Required value{separator}{detail}"),
        }
    }

    pub(crate) fn invalid(field: impl Into<String>, value: &Value, detail: &str) -> Self {
        Self {
            field: field.into(),
            reason: "FieldValueInvalid",
            message: format!("Invalid value: {value}: {detail}"),
        }
    }

    pub(super) fn unsupported(field: impl Into<String>, value: &str, supported: &[&str]) -> Self {
        let supported: Vec<_> = supported.iter().map(|value| format!("{value:?}")).collect();
        Self {
            field: field.into(),
            reason: "FieldValueNotSupported",
            message: format!(
                "Unsupported value: {value:?}: supported values: {}",
                supported.join(", ")
            ),
        }
    }

    pub(super) fn duplicate(field: impl Into<String>, value: &str) -> Self {
        Self {
            field: field.into(),
            reason: "FieldValueDuplicate",
            message: format!("Duplicate value: {value:?}"),
        }
    }

    pub(super) fn forbidden(field: impl Into<String>, detail: &str) -> Self {
        Self {
            field: field.into(),
            reason: "FieldValueForbidden",
            message: format!("Forbidden: {detail}"),
        }
    }
}

impl ApiError {
    pub fn new(code: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
            details: None,
            next: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "BadRequest", message)
    }

    /// The path does not exist.
    pub fn unknown_path() -> Self {
        Self::new(
            404,
            "NotFound",
            "the server could not find the requested resource",
        )
    }

    pub fn method_not_allowed() -> Self {
        Self::new(
            405,
            "MethodNotAllowed",
            "the server does not allow this method on the requested resource",
        )
    }

    /// Log the details, which can contain local paths, and hide them from the client.
    pub fn internal(source: &dyn std::error::Error) -> Self {
        tracing::error!("request failed: {source}");
        Self::new(500, "InternalError", "internal error; see the server log")
    }

    pub(crate) fn not_found(resource: &Resource, name: &str) -> Self {
        Self::about(resource, name, 404, "NotFound", "not found")
    }

    pub(super) fn already_exists(resource: &Resource, name: &str) -> Self {
        Self::about(resource, name, 409, "AlreadyExists", "already exists")
    }

    pub(crate) fn conflict(resource: &Resource, name: &str, detail: &str) -> Self {
        let mut error = Self::about(resource, name, 409, "Conflict", "");
        error.message = format!(
            "Operation cannot be fulfilled on {} {name:?}: {detail}",
            resource.qualify(resource.plural)
        );
        error
    }

    pub(super) fn changed(resource: &Resource, name: &str) -> Self {
        Self::conflict(
            resource,
            name,
            "the object has been modified; please apply your changes to the latest version and \
             try again",
        )
    }

    pub(crate) fn forbidden(resource: &Resource, name: &str, detail: &str) -> Self {
        let mut error = Self::about(resource, name, 403, "Forbidden", "");
        error.message = format!(
            "{} {name:?} is forbidden: {detail}",
            resource.qualify(resource.plural)
        );
        error
    }

    /// Whether an object was refused because its namespace is being deleted.
    pub(crate) fn is_namespace_terminating(&self) -> bool {
        let details = self.details.as_ref();
        details.is_some_and(|details| details["causes"][0]["reason"] == NAMESPACE_TERMINATING)
    }

    pub(crate) fn invalid(resource: &Resource, name: &str, causes: Vec<Cause>) -> Self {
        let text: Vec<_> = causes
            .iter()
            .map(|cause| format!("{}: {}", cause.field, cause.message))
            .collect();
        let text = match text.as_slice() {
            [single] => single.clone(),
            several => format!("[{}]", several.join(", ")),
        };
        Self {
            code: 422,
            reason: "Invalid",
            message: format!(
                "{} {name:?} is invalid: {text}",
                resource.qualify(resource.kind)
            ),
            details: Some(json!({
                "name": name,
                "group": resource.group,
                "kind": resource.kind,
                "causes": causes
                    .iter()
                    .map(|cause| json!({
                        "reason": cause.reason,
                        "message": cause.message,
                        "field": cause.field,
                    }))
                    .collect::<Vec<_>>(),
            })),
            next: None,
        }
    }

    fn about(resource: &Resource, name: &str, code: u16, reason: &'static str, text: &str) -> Self {
        Self {
            code,
            reason,
            message: format!("{} {name:?} {text}", resource.qualify(resource.plural)),
            details: Some(json!({
                "name": name,
                "group": resource.group,
                "kind": resource.plural,
            })),
            next: None,
        }
    }

    pub fn to_status(&self) -> Value {
        let mut status = json!({
            "kind": "Status",
            "apiVersion": "v1",
            "metadata": {},
            "status": "Failure",
            "message": self.message,
            "reason": self.reason,
            "code": self.code,
        });
        if let Some(details) = &self.details {
            status["details"] = details.clone();
        }
        if let Some(next) = &self.next {
            status["metadata"]["continue"] = next.as_str().into();
        }
        status
    }
}

/// Watch positions are the only store errors that clients can cause directly. Others are handled
/// where they occur, or are internal.
impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match &error {
            StoreError::Compacted {
                requested,
                compacted,
            } => Self::new(
                410,
                "Expired",
                format!("too old resource version: {requested} ({compacted})"),
            ),
            StoreError::FutureRevision { requested, current } => Self::new(
                504,
                "Timeout",
                format!("Too large resource version: {requested}, current: {current}"),
            ),
            StoreError::TooLarge(_) => Self::new(413, "RequestEntityTooLarge", error.to_string()),
            _ => Self::internal(&error),
        }
    }
}
